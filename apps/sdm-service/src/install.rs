//! Installer hooks (Velopack). Setup.exe and Update.exe start `sdm.exe` with a hook
//! argument right after installing, after an update and before uninstalling; this module
//! does there what `scripts/install-dev.ps1` / `uninstall-dev.ps1` do for a dev install.
//!
//! Installed layout (per user, no admin rights):
//!
//! ```text
//! %LOCALAPPDATA%\SuperDownloadManager.App\Update.exe        Velopack updater/uninstaller
//! %LOCALAPPDATA%\SuperDownloadManager.App\current\sdm.exe   sdm-ui, sdm-host, sdm-cli, sdm.ico
//! ```
//!
//! `current\` keeps its path across updates, so the native-messaging manifest, the
//! shortcut and the autostart entry stay valid. Velopack itself adds the Settings › Apps
//! entry and removes the program folder; user data (%LOCALAPPDATA%\SuperDownloadManager)
//! is never touched.

use sdm_platform::shell;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// Must match `HOST_NAME` in sdm-host.
const NATIVE_HOST: &str = "com.superdownloadmanager.host";

/// Run the installer hook this process was started for (then exit), or return at once.
/// Call before anything else in `main`.
pub fn handle_hooks() {
    velopack::VelopackApp::build()
        .set_app_user_model_id(sdm_platform::AUMID)
        // A downloaded update is applied by `update::apply_pending` once this process
        // knows it is the only SDM running (see main).
        .set_auto_apply_on_startup(false)
        .on_after_install_fast_callback(|v| after_install(&v.to_string()))
        .on_after_update_fast_callback(|v| after_update(&v.to_string()))
        .on_before_uninstall_fast_callback(|v| before_uninstall(&v.to_string()))
        .run();
}

/// Where this copy lives: `dir` holds the executables, `root` is the install folder.
struct Here {
    exe: PathBuf,
    dir: PathBuf,
    root: PathBuf,
}

fn here() -> Option<Here> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?.to_path_buf();
    let root = dir.parent()?.to_path_buf();
    Some(Here { exe, dir, root })
}

fn after_install(version: &str) {
    let Some(me) = here() else { return };
    log(&format!("install {version} in {}", me.dir.display()));
    run_host(&me, "--register");
    add_shortcut(&me);
    shell::register_app_identity(icon(&me).as_deref());
    if let Err(e) = shell::register_link_handlers(&me.exe) {
        log(&format!("magnet/.torrent handlers not registered: {e}"));
    }
}

/// Refresh only what points at this install: a user who removed the shortcut or uses
/// another copy for the browser keeps it that way.
fn after_update(version: &str) {
    let Some(me) = here() else { return };
    log(&format!("updated to {version} in {}", me.dir.display()));
    if host_registered_here(&me) {
        run_host(&me, "--register");
    }
    if shortcut_is_ours(&me) {
        add_shortcut(&me);
    }
    if shell::app_identity_icon().is_some_and(|i| shell::is_inside(&i, &me.root)) {
        shell::register_app_identity(icon(&me).as_deref());
    }
}

fn before_uninstall(version: &str) {
    let Some(me) = here() else { return };
    log(&format!("uninstall {version} from {}", me.dir.display()));
    stop_service(&me);
    if host_registered_here(&me) {
        run_host(&me, "--unregister");
    }
    if shortcut_is_ours(&me)
        && let Some(lnk) = shell::start_menu_shortcut()
    {
        let _ = std::fs::remove_file(lnk);
    }
    if shell::autostart_command()
        .is_some_and(|c| shell::is_inside(Path::new(c.trim_matches('"')), &me.root))
    {
        let _ = sdm_platform::set_autostart(false, "");
    }
    if shell::app_identity_icon().is_none_or(|i| shell::is_inside(&i, &me.root)) {
        shell::unregister_app_identity();
    }
    shell::unregister_link_handlers(&me.exe);
}

fn icon(me: &Here) -> Option<PathBuf> {
    Some(me.dir.join("sdm.ico")).filter(|p| p.exists())
}

fn add_shortcut(me: &Here) {
    let Some(lnk) = shell::start_menu_shortcut() else {
        return;
    };
    let icon = icon(me);
    let s = shell::Shortcut {
        target: &me.exe,
        args: "--show",
        icon: icon.as_deref(),
        description: sdm_platform::APP_NAME,
        app_id: Some(sdm_platform::AUMID),
    };
    if let Err(e) = shell::create_shortcut(&lnk, &s) {
        log(&format!("shortcut {}: {e}", lnk.display()));
    }
}

fn shortcut_is_ours(me: &Here) -> bool {
    shell::start_menu_shortcut()
        .and_then(|l| shell::shortcut_target(&l))
        .is_some_and(|t| shell::is_inside(&t, &me.root))
}

/// Whether the browsers' native-messaging manifest starts this copy's sdm-host.
fn host_registered_here(me: &Here) -> bool {
    let manifest = sdm_platform::data_dir()
        .join("native-host")
        .join(format!("{NATIVE_HOST}.json"));
    std::fs::read(manifest)
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| v.get("path").and_then(|p| p.as_str()).map(PathBuf::from))
        .is_some_and(|p| shell::is_inside(&p, &me.root))
}

fn run_host(me: &Here, arg: &str) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let exe = me.dir.join("sdm-host.exe");
    let r = Command::new(&exe)
        .arg(arg)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    match r {
        Ok(s) if s.success() => log(&format!("sdm-host {arg}: ok")),
        Ok(s) => log(&format!("sdm-host {arg}: exit {s}")),
        Err(e) => log(&format!("sdm-host {arg}: {e}")),
    }
}

/// Ask a running service from this install to quit (saving download state) before
/// Velopack stops whatever still runs from the folder.
fn stop_service(me: &Here) {
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };
    rt.block_on(async {
        let Ok(c) = sdm_ipc::Client::connect().await else {
            return;
        };
        let v: serde_json::Value = c
            .call("version", serde_json::Value::Null)
            .await
            .unwrap_or_default();
        let ours = v
            .get("exe")
            .and_then(|e| e.as_str())
            .is_some_and(|e| shell::is_inside(Path::new(e), &me.root));
        if !ours {
            return;
        }
        let _ = c
            .call::<serde_json::Value>("quit", serde_json::Value::Null)
            .await;
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if sdm_ipc::Client::connect().await.is_err() {
                break;
            }
        }
    });
}

/// Hooks run without a console or the service log: append to logs\install.log.
fn log(msg: &str) {
    let dir = sdm_platform::data_dir().join("logs");
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("install.log"))
    {
        let _ = writeln!(
            f,
            "{} {msg}",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
        );
    }
}
