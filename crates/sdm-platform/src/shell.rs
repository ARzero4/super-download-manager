//! Shell integration used by the installer hooks: Start-menu shortcuts, the toast
//! identity's icon and the autostart entry. Windows only; elsewhere these do nothing.

use crate::{APP_ID, APP_NAME, AUMID};
use std::io;
use std::path::{Path, PathBuf};

/// What a `.lnk` shortcut starts.
pub struct Shortcut<'a> {
    pub target: &'a Path,
    pub args: &'a str,
    pub icon: Option<&'a Path>,
    pub description: &'a str,
    /// AppUserModelID stamped on the shortcut, so toasts and taskbar pins group with
    /// the running app.
    pub app_id: Option<&'a str>,
}

/// SDM's shortcut in the current user's Start menu.
pub fn start_menu_shortcut() -> Option<PathBuf> {
    start_menu_programs().map(|d| d.join(format!("{APP_NAME}.lnk")))
}

/// The current user's Start menu "Programs" folder.
pub fn start_menu_programs() -> Option<PathBuf> {
    #[cfg(windows)]
    return win::programs_folder();
    #[cfg(not(windows))]
    None
}

/// Create (or replace) a shortcut at `link`.
pub fn create_shortcut(link: &Path, s: &Shortcut) -> io::Result<()> {
    #[cfg(windows)]
    {
        if let Some(dir) = link.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let (link, target, args, icon, desc) = (
            link.to_path_buf(),
            s.target.to_path_buf(),
            s.args.to_string(),
            s.icon.map(Path::to_path_buf),
            s.description.to_string(),
        );
        let app_id = s.app_id.map(str::to_string);
        win::on_sta(move || {
            win::create(
                &link,
                &target,
                &args,
                icon.as_deref(),
                &desc,
                app_id.as_deref(),
            )
        })
    }
    #[cfg(not(windows))]
    {
        let _ = (link, s);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "shortcuts are Windows only",
        ))
    }
}

/// The program a shortcut starts, if `link` is a readable shortcut.
pub fn shortcut_target(link: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let link = link.to_path_buf();
        win::on_sta(move || win::target(&link)).ok()
    }
    #[cfg(not(windows))]
    {
        let _ = link;
        None
    }
}

/// Register the toast identity (display name and icon) for this user.
pub fn register_app_identity(icon: Option<&Path>) {
    #[cfg(windows)]
    {
        use winreg::RegKey;
        use winreg::enums::HKEY_CURRENT_USER;
        if let Ok((k, _)) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(app_id_key()) {
            let _ = k.set_value("DisplayName", &APP_NAME);
            if let Some(i) = icon {
                let _ = k.set_value("IconUri", &i.to_string_lossy().into_owned());
            }
        }
    }
    #[cfg(not(windows))]
    let _ = icon;
}

/// The icon registered for the toast identity.
pub fn app_identity_icon() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        use winreg::RegKey;
        use winreg::enums::HKEY_CURRENT_USER;
        let k = RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey(app_id_key())
            .ok()?;
        k.get_value::<String, _>("IconUri").ok().map(PathBuf::from)
    }
    #[cfg(not(windows))]
    None
}

/// Remove the toast identity.
pub fn unregister_app_identity() {
    #[cfg(windows)]
    {
        use winreg::RegKey;
        use winreg::enums::HKEY_CURRENT_USER;
        let _ = RegKey::predef(HKEY_CURRENT_USER).delete_subkey_all(app_id_key());
    }
}

#[cfg(windows)]
fn app_id_key() -> String {
    format!(r"Software\Classes\AppUserModelId\{AUMID}")
}

/// The command SDM is started with at sign-in, if autostart is on.
pub fn autostart_command() -> Option<String> {
    #[cfg(windows)]
    {
        use winreg::RegKey;
        use winreg::enums::HKEY_CURRENT_USER;
        RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Run")
            .ok()?
            .get_value::<String, _>(APP_ID)
            .ok()
    }
    #[cfg(not(windows))]
    None
}

/// Whether `path` lies inside `dir` (case-insensitive on Windows, as paths are there).
pub fn is_inside(path: &Path, dir: &Path) -> bool {
    let norm = |p: &Path| {
        let s = p.to_string_lossy().replace('/', "\\");
        let s = s
            .trim_start_matches(r"\\?\")
            .trim_end_matches('\\')
            .to_string();
        if cfg!(windows) { s.to_lowercase() } else { s }
    };
    let (p, d) = (norm(path), norm(dir));
    !d.is_empty() && (p == d || p.starts_with(&format!("{d}\\")))
}

#[cfg(windows)]
mod win {
    use std::io;
    use std::path::{Path, PathBuf};
    use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
    use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
    use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PropVariantClear};
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoTaskMemFree, CoUninitialize, IPersistFile, STGM_READ,
    };
    use windows::Win32::System::Variant::VT_LPWSTR;
    use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
    use windows::Win32::UI::Shell::{
        FOLDERID_Programs, IShellLinkW, KF_FLAG_DEFAULT, SHGetKnownFolderPath, SHStrDupW, ShellLink,
    };
    use windows::core::{HSTRING, Interface};

    fn err(e: windows::core::Error) -> io::Error {
        io::Error::other(e.message())
    }

    /// Run COM work on a short-lived single-threaded-apartment thread (the shell link
    /// object is apartment-threaded; the caller may be on a pool thread in the MTA).
    pub fn on_sta<T: Send + 'static>(
        f: impl FnOnce() -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        std::thread::spawn(move || unsafe {
            let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            if hr.is_err() && hr != RPC_E_CHANGED_MODE {
                return Err(io::Error::other(format!("COM init failed: {hr:?}")));
            }
            let r = f();
            if hr.is_ok() {
                CoUninitialize();
            }
            r
        })
        .join()
        .unwrap_or_else(|_| Err(io::Error::other("shortcut thread panicked")))
    }

    pub fn programs_folder() -> Option<PathBuf> {
        unsafe {
            let p = SHGetKnownFolderPath(&FOLDERID_Programs, KF_FLAG_DEFAULT, None).ok()?;
            let s = p.to_string().ok();
            CoTaskMemFree(Some(p.0 as _));
            s.map(PathBuf::from)
        }
    }

    pub fn create(
        link: &Path,
        target: &Path,
        args: &str,
        icon: Option<&Path>,
        description: &str,
        app_id: Option<&str>,
    ) -> io::Result<()> {
        unsafe {
            let sl: IShellLinkW =
                CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).map_err(err)?;
            sl.SetPath(&HSTRING::from(target.as_os_str()))
                .map_err(err)?;
            sl.SetArguments(&HSTRING::from(args)).map_err(err)?;
            if let Some(dir) = target.parent() {
                sl.SetWorkingDirectory(&HSTRING::from(dir.as_os_str()))
                    .map_err(err)?;
            }
            if let Some(i) = icon {
                sl.SetIconLocation(&HSTRING::from(i.as_os_str()), 0)
                    .map_err(err)?;
            }
            sl.SetDescription(&HSTRING::from(description))
                .map_err(err)?;
            if let Some(id) = app_id {
                // VT_LPWSTR with a COM-allocated copy (what InitPropVariantFromString
                // does), freed by PropVariantClear.
                let mut pv = PROPVARIANT::default();
                (*pv.Anonymous.Anonymous).vt = VT_LPWSTR;
                (*pv.Anonymous.Anonymous).Anonymous.pwszVal =
                    SHStrDupW(&HSTRING::from(id)).map_err(err)?;
                let store: Result<IPropertyStore, _> = sl.cast();
                let r = store.and_then(|st| {
                    st.SetValue(&PKEY_AppUserModel_ID, &pv)?;
                    st.Commit()
                });
                let _ = PropVariantClear(&mut pv);
                r.map_err(err)?;
            }
            let file: IPersistFile = sl.cast().map_err(err)?;
            file.Save(&HSTRING::from(link.as_os_str()), true)
                .map_err(err)
        }
    }

    pub fn target(link: &Path) -> io::Result<PathBuf> {
        unsafe {
            let sl: IShellLinkW =
                CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).map_err(err)?;
            let file: IPersistFile = sl.cast().map_err(err)?;
            file.Load(&HSTRING::from(link.as_os_str()), STGM_READ)
                .map_err(err)?;
            let mut buf = [0u16; 1024];
            sl.GetPath(&mut buf, std::ptr::null_mut(), 0).map_err(err)?;
            let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            Ok(PathBuf::from(String::from_utf16_lossy(&buf[..n])))
        }
    }
}

// ------------------------------------------------------------------ magnet: and .torrent

/// Registry names for SDM's link handlers (per user, HKCU\Software\Classes).
const MAGNET: &str = r"Software\Classes\magnet";
const TORRENT_EXT: &str = r"Software\Classes\.torrent";
const TORRENT_PROGID: &str = r"Software\Classes\SuperDownloadManager.torrent";

/// Open `magnet:` links and `.torrent` files with `exe` (`sdm.exe "<link or file>"`).
/// Per user, no admin rights. Windows may still ask the user to confirm the default.
pub fn register_link_handlers(exe: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use winreg::RegKey;
        use winreg::enums::HKEY_CURRENT_USER;
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let command = format!("\"{}\" \"%1\"", exe.display());
        // The exe carries the app icon (apps/sdm-service/build.rs).
        let icon = format!("\"{}\",0", exe.display());
        let (magnet, _) = hkcu.create_subkey(MAGNET)?;
        magnet.set_value("", &"URL:Magnet link")?;
        magnet.set_value("URL Protocol", &"")?;
        let (cmd, _) = hkcu.create_subkey(format!(r"{MAGNET}\shell\open\command"))?;
        cmd.set_value("", &command)?;
        hkcu.create_subkey(format!(r"{MAGNET}\DefaultIcon"))?.0.set_value("", &icon)?;
        let (progid, _) = hkcu.create_subkey(TORRENT_PROGID)?;
        progid.set_value("", &"Torrent file")?;
        hkcu.create_subkey(format!(r"{TORRENT_PROGID}\DefaultIcon"))?.0.set_value("", &icon)?;
        let (cmd, _) = hkcu.create_subkey(format!(r"{TORRENT_PROGID}\shell\open\command"))?;
        cmd.set_value("", &command)?;
        let (ext, _) = hkcu.create_subkey(TORRENT_EXT)?;
        ext.set_value("", &"SuperDownloadManager.torrent")?;
        // Explorer caches file-type icons; tell it they changed.
        unsafe {
            use windows::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};
            SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None);
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = exe;
        Ok(())
    }
}

/// The address scheme of notification buttons, `sdm-toast:<token>`. Windows starts
/// `sdm.exe "sdm-toast:<token>"` for a click, which hands it to the running service, so
/// the buttons work with no SDM window open.
pub const TOAST_SCHEME: &str = "sdm-toast";
const TOAST_KEY: &str = r"Software\Classes\sdm-toast";

/// Point the notification-button scheme at `exe` (per user, no admin rights; SDM is its
/// only user). Cheap enough to run at every start, which keeps it right after a move.
pub fn register_toast_handler(exe: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use winreg::RegKey;
        use winreg::enums::HKEY_CURRENT_USER;
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let (key, _) = hkcu.create_subkey(TOAST_KEY)?;
        key.set_value("", &"URL:SDM notification action")?;
        key.set_value("URL Protocol", &"")?;
        let (cmd, _) = hkcu.create_subkey(format!(r"{TOAST_KEY}\shell\open\command"))?;
        cmd.set_value("", &format!("\"{}\" \"%1\"", exe.display()))?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = exe;
        Ok(())
    }
}

/// Remove the handlers, but only those that point at `exe` (another app may own them).
pub fn unregister_link_handlers(exe: &Path) {
    #[cfg(windows)]
    {
        use winreg::RegKey;
        use winreg::enums::HKEY_CURRENT_USER;
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let points_here = |key: &str| {
            hkcu.open_subkey(format!(r"{key}\shell\open\command"))
                .and_then(|k| k.get_value::<String, _>(""))
                .is_ok_and(|c| c.to_ascii_lowercase().contains(&exe.display().to_string().to_ascii_lowercase()))
        };
        if points_here(MAGNET) {
            let _ = hkcu.delete_subkey_all(MAGNET);
        }
        if points_here(TOAST_KEY) {
            let _ = hkcu.delete_subkey_all(TOAST_KEY);
        }
        if points_here(TORRENT_PROGID) {
            let _ = hkcu.delete_subkey_all(TORRENT_PROGID);
            if hkcu.open_subkey(TORRENT_EXT).and_then(|k| k.get_value::<String, _>("")).is_ok_and(|v| v == "SuperDownloadManager.torrent") {
                let _ = hkcu.delete_subkey_all(TORRENT_EXT);
            }
        }
    }
    #[cfg(not(windows))]
    let _ = exe;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inside_is_prefix_on_whole_components() {
        assert!(is_inside(
            Path::new(r"C:\Apps\SDM\current\sdm.exe"),
            Path::new(r"c:\apps\sdm")
        ));
        assert!(is_inside(
            Path::new(r"C:\Apps\SDM"),
            Path::new(r"C:\Apps\SDM\")
        ));
        assert!(!is_inside(
            Path::new(r"C:\Apps\SDM2\sdm.exe"),
            Path::new(r"C:\Apps\SDM")
        ));
        assert!(!is_inside(Path::new(r"C:\x.exe"), Path::new("")));
    }

    #[test]
    #[cfg(windows)]
    fn shortcut_roundtrip() {
        let dir = std::env::temp_dir().join(format!("sdm-lnk-{}", std::process::id()));
        let link = dir.join("sub").join("Test.lnk");
        let target = std::env::current_exe().unwrap();
        let s = Shortcut {
            target: &target,
            args: "--show",
            icon: None,
            description: "test",
            app_id: Some(AUMID),
        };
        create_shortcut(&link, &s).unwrap();
        assert!(link.exists());
        let got = shortcut_target(&link).unwrap();
        assert!(
            got.to_string_lossy()
                .eq_ignore_ascii_case(&target.to_string_lossy()),
            "{got:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(windows)]
    fn programs_folder_exists() {
        let p = start_menu_programs().unwrap();
        assert!(p.ends_with(r"Start Menu\Programs"), "{p:?}");
    }
}
