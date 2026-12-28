//! Windows Firewall and the torrent engine: whether incoming connections to a program are
//! allowed, and a way to allow them (one admin prompt). SDM installs per user, without admin
//! rights, so it can't add the rule at install time.

use std::path::Path;

/// What Windows Firewall does with incoming connections to a program.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FirewallStatus {
    /// An enabled inbound rule allows it on the current network.
    Allowed,
    /// An enabled inbound rule blocks it (block rules win over allow rules).
    Blocked,
    /// No rule: Windows asks the first time it listens, or blocks it quietly.
    NoRule,
    /// The firewall is off for the current network.
    Off,
    /// Couldn't tell (not Windows, or the firewall service didn't answer).
    #[default]
    Unknown,
}

impl FirewallStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            FirewallStatus::Allowed => "allowed",
            FirewallStatus::Blocked => "blocked",
            FirewallStatus::NoRule => "no_rule",
            FirewallStatus::Off => "off",
            FirewallStatus::Unknown => "unknown",
        }
    }
}

/// Whether incoming connections to `exe` get through on the networks in use now.
pub fn app_status(exe: &Path) -> FirewallStatus {
    imp::app_status(exe)
}

/// Replace every inbound rule for `exe` with one that allows it on all networks. Shows the
/// Windows admin prompt and waits for it; `Err` if the user said no or netsh failed.
pub fn allow_app(exe: &Path, rule_name: &str) -> Result<(), String> {
    imp::allow_app(exe, rule_name)
}

/// The command line `allow_app` runs (elevated) through `cmd.exe /s /c`.
fn allow_command(exe: &Path, rule_name: &str) -> String {
    let exe = exe.display().to_string();
    let name: String = rule_name.chars().filter(|c| *c != '"').collect();
    format!(
        "\"netsh advfirewall firewall delete rule name=all dir=in program=\"{exe}\" & \
         netsh advfirewall firewall add rule name=\"{name}\" dir=in action=allow program=\"{exe}\" enable=yes profile=any\""
    )
}

#[cfg(windows)]
mod imp {
    use super::FirewallStatus;
    use std::path::Path;
    use windows::Win32::Foundation::{CloseHandle, RPC_E_CHANGED_MODE, VARIANT_FALSE};
    use windows::Win32::NetworkManagement::WindowsFirewall::{
        INetFwPolicy2, INetFwRule, NET_FW_ACTION_ALLOW, NET_FW_ACTION_BLOCK, NET_FW_PROFILE_TYPE2, NET_FW_RULE_DIR_IN,
        NetFwPolicy2,
    };
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
    };
    use windows::Win32::System::Ole::IEnumVARIANT;
    use windows::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};
    use windows::Win32::System::Variant::{VARIANT, VT_DISPATCH};
    use windows::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
    use windows::core::{HSTRING, Interface, PCWSTR, w};

    /// Each check runs on a short-lived STA thread (callers may be pool threads in the MTA).
    pub fn app_status(exe: &Path) -> FirewallStatus {
        let exe = exe.to_path_buf();
        std::thread::spawn(move || unsafe {
            let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            if hr.is_err() && hr != RPC_E_CHANGED_MODE {
                return FirewallStatus::Unknown;
            }
            let r = status_sta(&exe).unwrap_or(FirewallStatus::Unknown);
            if hr.is_ok() {
                CoUninitialize();
            }
            r
        })
        .join()
        .unwrap_or(FirewallStatus::Unknown)
    }

    fn norm(p: &str) -> String {
        p.trim().trim_matches('"').replace('/', "\\").to_lowercase()
    }

    fn status_sta(exe: &Path) -> windows::core::Result<FirewallStatus> {
        unsafe {
            let policy: INetFwPolicy2 = CoCreateInstance(&NetFwPolicy2, None, CLSCTX_INPROC_SERVER)?;
            let active = policy.CurrentProfileTypes()?;
            let on = [1, 2, 4]
                .into_iter()
                .filter(|bit| active & bit != 0)
                .any(|bit| policy.get_FirewallEnabled(NET_FW_PROFILE_TYPE2(bit)).map(|e| e != VARIANT_FALSE).unwrap_or(true));
            if !on {
                return Ok(FirewallStatus::Off);
            }
            let want = norm(&exe.display().to_string());
            let rules = policy.Rules()?;
            let en: IEnumVARIANT = rules._NewEnum()?.cast()?;
            let (mut allowed, mut blocked) = (false, false);
            loop {
                let mut v = [VARIANT::default()];
                let mut got = 0u32;
                if en.Next(&mut v, &mut got).is_err() || got == 0 {
                    break;
                }
                let var = &v[0].Anonymous.Anonymous;
                if var.vt != VT_DISPATCH {
                    continue;
                }
                let Some(disp) = (*var.Anonymous.pdispVal).clone() else { continue };
                let Ok(rule) = disp.cast::<INetFwRule>() else { continue };
                let Ok(app) = rule.ApplicationName() else { continue };
                if app.is_empty() || norm(&app.to_string()) != want {
                    continue;
                }
                let inbound = rule.Direction().is_ok_and(|d| d == NET_FW_RULE_DIR_IN);
                let enabled = rule.Enabled().is_ok_and(|e| e != VARIANT_FALSE);
                let here = rule.Profiles().is_ok_and(|p| p & active != 0);
                if !(inbound && enabled && here) {
                    continue;
                }
                match rule.Action() {
                    Ok(a) if a == NET_FW_ACTION_BLOCK => blocked = true,
                    Ok(a) if a == NET_FW_ACTION_ALLOW => allowed = true,
                    _ => {}
                }
            }
            Ok(if blocked {
                FirewallStatus::Blocked
            } else if allowed {
                FirewallStatus::Allowed
            } else {
                FirewallStatus::NoRule
            })
        }
    }

    pub fn allow_app(exe: &Path, rule_name: &str) -> Result<(), String> {
        let params = HSTRING::from(format!("/s /c {}", super::allow_command(exe, rule_name)));
        let mut info = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS,
            lpVerb: w!("runas"),
            lpFile: w!("cmd.exe"),
            lpParameters: PCWSTR(params.as_ptr()),
            nShow: SW_HIDE.0,
            ..Default::default()
        };
        unsafe {
            ShellExecuteExW(&mut info).map_err(|e| {
                // ERROR_CANCELLED: the user said no at the admin prompt.
                if e.code().0 as u32 == 0x8007_04C7 { "Windows didn't get permission to change the firewall.".to_string() } else { e.message() }
            })?;
            if info.hProcess.is_invalid() {
                return Err("the firewall change didn't start".into());
            }
            WaitForSingleObject(info.hProcess, INFINITE);
            let mut code = 1u32;
            let _ = GetExitCodeProcess(info.hProcess, &mut code);
            let _ = CloseHandle(info.hProcess);
            if code == 0 { Ok(()) } else { Err(format!("netsh couldn't add the firewall rule (exit code {code})")) }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::FirewallStatus;
    use std::path::Path;

    pub fn app_status(_exe: &Path) -> FirewallStatus {
        FirewallStatus::Unknown
    }

    pub fn allow_app(_exe: &Path, _rule_name: &str) -> Result<(), String> {
        Err("only Windows Firewall is supported".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allow_command_quotes_the_path_and_drops_quotes_from_the_name() {
        let c = allow_command(Path::new(r"C:\Users\A & B\AppData\Local\SDM\sdm-torrent.exe"), "SDM \"torrents\"");
        assert!(c.starts_with('"') && c.ends_with('"'), "{c}");
        assert!(c.contains(r#"program="C:\Users\A & B\AppData\Local\SDM\sdm-torrent.exe""#), "{c}");
        assert!(c.contains(r#"name="SDM torrents""#), "{c}");
        assert!(c.contains("delete rule name=all dir=in") && c.contains("action=allow") && c.contains("profile=any"));
    }

    #[test]
    #[cfg(windows)]
    fn status_of_a_program_without_rules() {
        // Answers without hanging; a path no rule names has no rule (or the firewall is off).
        let s = app_status(Path::new(r"C:\no\such\sdm-test-program.exe"));
        assert!(matches!(s, FirewallStatus::NoRule | FirewallStatus::Off | FirewallStatus::Unknown), "{s:?}");
    }
}

#[cfg(all(test, windows))]
mod probe {
    /// Manual check: `SDM_FW_EXE=<a program with an inbound rule> cargo test -p sdm-platform firewall_probe -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn firewall_probe() {
        let exe = std::env::var("SDM_FW_EXE").expect("set SDM_FW_EXE");
        let s = super::app_status(std::path::Path::new(&exe));
        println!("{exe}: {s:?}");
        assert_ne!(s, super::FirewallStatus::Unknown);
    }
}
