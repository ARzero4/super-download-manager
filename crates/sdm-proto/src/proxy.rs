//! Proxy choice: the `proxy_mode` setting and what a proxy lookup decided for one URL.

use crate::Settings;

/// Follow Windows: its PAC script / auto-detection if set, else its manual proxy, else direct.
pub const AUTO: &str = "auto";
/// Always connect directly.
pub const NONE: &str = "none";
/// The `proxy` setting.
pub const MANUAL: &str = "manual";
/// The PAC script at `proxy_pac_url`.
pub const PAC: &str = "pac";

/// Serde default for a missing `proxy_mode`: empty, so that
/// [`Settings::normalize_proxy_mode`] can tell an old settings file from a chosen mode.
pub(crate) fn unset_mode() -> String {
    String::new()
}

/// Where a request for one URL should go.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ProxyDecision {
    Direct,
    /// Proxy URLs in the order to try, e.g. `http://h:8080`, `socks5h://h:1080`.
    Proxies(Vec<String>),
}

impl ProxyDecision {
    /// The proxy to use (SDM uses the first one; it doesn't fail over).
    pub fn first(&self) -> Option<&str> {
        match self {
            Self::Direct => None,
            Self::Proxies(v) => v.first().map(String::as_str),
        }
    }
}

impl Settings {
    /// Make `proxy_mode` one of the known modes. Settings saved before it existed have it
    /// empty: they used `proxy` if set ("manual"), else the system proxy ("auto").
    pub fn normalize_proxy_mode(&mut self) {
        for v in [&mut self.proxy, &mut self.proxy_pac_url] {
            if v.as_deref().is_some_and(|x| x.trim().is_empty()) {
                *v = None;
            }
        }
        let mode = self.proxy_mode.trim().to_ascii_lowercase();
        self.proxy_mode = match mode.as_str() {
            "" if self.proxy.is_some() => MANUAL,
            "none" | "direct" => NONE,
            "manual" => MANUAL,
            "pac" => PAC,
            _ => AUTO,
        }
        .to_string();
    }

    /// The manual proxy, when the mode uses it.
    pub fn manual_proxy(&self) -> Option<String> {
        if self.proxy_mode == MANUAL { self.proxy.clone() } else { None }
    }

    /// Whether proxies are looked up per URL (PAC / Windows settings).
    pub fn proxy_per_url(&self) -> bool {
        self.proxy_mode == AUTO || self.proxy_mode == PAC
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(json: &str) -> Settings {
        let mut s: Settings = serde_json::from_str(json).unwrap();
        s.normalize_proxy_mode();
        s
    }

    #[test]
    fn old_settings_files_keep_their_proxy() {
        let s = load(r#"{"download_dir":"C:\\D","proxy":"http://corp:8080"}"#);
        assert_eq!(s.proxy_mode, MANUAL);
        assert_eq!(s.manual_proxy().as_deref(), Some("http://corp:8080"));
        assert!(!s.proxy_per_url());

        let s = load(r#"{"download_dir":"C:\\D","proxy":null}"#);
        assert_eq!(s.proxy_mode, AUTO);
        let s = load(r#"{"proxy":"  "}"#);
        assert_eq!((s.proxy_mode.as_str(), s.proxy), (AUTO, None));
    }

    #[test]
    fn a_chosen_mode_is_kept() {
        // "auto" with a leftover manual proxy stays automatic.
        let s = load(r#"{"proxy":"http://corp:8080","proxy_mode":"auto"}"#);
        assert_eq!(s.proxy_mode, AUTO);
        assert_eq!(s.manual_proxy(), None);
        assert!(s.proxy_per_url());
        let s = load(r#"{"proxy_mode":" PAC ","proxy_pac_url":"http://wpad/proxy.pac"}"#);
        assert_eq!(s.proxy_mode, PAC);
        assert_eq!(load(r#"{"proxy_mode":"Direct"}"#).proxy_mode, NONE);
        assert_eq!(load(r#"{"proxy_mode":"what"}"#).proxy_mode, AUTO);
    }

    #[test]
    fn new_settings_default_to_auto() {
        let mut s = Settings::default();
        assert_eq!(s.proxy_mode, AUTO);
        s.normalize_proxy_mode();
        assert_eq!(s.proxy_mode, AUTO);
        let back: Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn first_proxy() {
        assert_eq!(ProxyDecision::Direct.first(), None);
        assert_eq!(ProxyDecision::Proxies(vec!["http://a:1".into(), "http://b:2".into()]).first(), Some("http://a:1"));
    }
}
