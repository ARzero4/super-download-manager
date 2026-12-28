//! Saved site logins in the Windows Credential Manager (Control Panel › Credential
//! Manager › Windows Credentials), one generic credential per site, protected by Windows
//! for the current user. Other platforms keep nothing (logins last until SDM exits).

/// Credential name for a site.
pub fn target(host: &str) -> String {
    format!("{}/site:{}", super::APP_ID, host.to_ascii_lowercase())
}

#[cfg(windows)]
mod imp {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::Security::Credentials::{
        CRED_FLAGS, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree, CredReadW, CredWriteW,
    };
    use windows::core::{HSTRING, PWSTR};

    pub fn save(host: &str, user: &str, password: &str) -> std::io::Result<()> {
        let target = HSTRING::from(super::target(host));
        let user = HSTRING::from(user);
        let mut blob: Vec<u8> = password.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        let cred = CREDENTIALW {
            Flags: CRED_FLAGS(0),
            Type: CRED_TYPE_GENERIC,
            TargetName: PWSTR(target.as_ptr() as *mut u16),
            Comment: PWSTR::null(),
            LastWritten: FILETIME::default(),
            CredentialBlobSize: blob.len() as u32,
            CredentialBlob: blob.as_mut_ptr(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            AttributeCount: 0,
            Attributes: std::ptr::null_mut(),
            TargetAlias: PWSTR::null(),
            UserName: PWSTR(user.as_ptr() as *mut u16),
        };
        // SAFETY: every pointer in `cred` points into locals that outlive the call.
        let r = unsafe { CredWriteW(&cred, 0) };
        blob.fill(0);
        r.map_err(|e| std::io::Error::other(e.to_string()))
    }

    pub fn load(host: &str) -> Option<(String, String)> {
        let target = HSTRING::from(super::target(host));
        let mut p: *mut CREDENTIALW = std::ptr::null_mut();
        // SAFETY: CredReadW fills `p` with a buffer we free with CredFree below.
        unsafe { CredReadW(&target, CRED_TYPE_GENERIC, None, &mut p) }.ok()?;
        // SAFETY: `p` is valid until CredFree; the blob holds `CredentialBlobSize` bytes.
        let out = unsafe {
            let c = &*p;
            let user = if c.UserName.is_null() { String::new() } else { c.UserName.to_string().unwrap_or_default() };
            // An empty password comes back as a null blob: no slice from a null pointer.
            let bytes: &[u8] = if c.CredentialBlob.is_null() || c.CredentialBlobSize == 0 {
                &[]
            } else {
                std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize)
            };
            let units: Vec<u16> = bytes.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect();
            (user, String::from_utf16_lossy(&units))
        };
        // SAFETY: allocated by CredReadW.
        unsafe { CredFree(p as *const _) };
        Some(out)
    }

    pub fn delete(host: &str) {
        let target = HSTRING::from(super::target(host));
        // SAFETY: plain call with a valid string; a missing credential is fine.
        let _ = unsafe { CredDeleteW(&target, CRED_TYPE_GENERIC, None) };
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn save(_: &str, _: &str, _: &str) -> std::io::Result<()> {
        Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "saved logins need Windows"))
    }
    pub fn load(_: &str) -> Option<(String, String)> {
        None
    }
    pub fn delete(_: &str) {}
}

/// Save a site's login (replaces an earlier one).
pub fn save(host: &str, user: &str, password: &str) -> std::io::Result<()> {
    imp::save(host, user, password)
}

/// A site's saved login: (user name, password).
pub fn load(host: &str) -> Option<(String, String)> {
    imp::load(host)
}

pub fn delete(host: &str) {
    imp::delete(host)
}

#[cfg(all(test, windows))]
mod tests {
    #[test]
    fn save_load_delete_round_trip() {
        let host = format!("sdm-test-{}.invalid", std::process::id());
        super::save(&host, "user ü", "pässword 🔑").unwrap();
        assert_eq!(super::load(&host), Some(("user ü".into(), "pässword 🔑".into())));
        super::save(&host, "other", "new").unwrap();
        assert_eq!(super::load(&host), Some(("other".into(), "new".into())));
        super::delete(&host);
        assert_eq!(super::load(&host), None);
        // An empty password (no credential blob at all).
        super::save(&host, "nobody", "").unwrap();
        assert_eq!(super::load(&host), Some(("nobody".into(), String::new())));
        super::delete(&host);
    }
}
