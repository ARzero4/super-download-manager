//! Proxy per URL (5.15): with `proxy_mode` "auto" or "pac" the service plugs in a resolver
//! (Windows' PAC script / auto-detection / manual proxy, or a given PAC script) and each
//! download gets a client for the proxy it decided. Site profiles with their own proxy or
//! "direct" still win; "manual" and "none" use the global client.

use super::{ClientKey, Manager};
use sdm_proto::Settings;
pub use sdm_proto::proxy::ProxyDecision;

/// Decides the proxy for a URL: `(url, pac)` where `pac` is `None` to follow the Windows
/// settings, or the PAC script URL of `proxy_mode` "pac" (empty = auto-detection). The
/// service passes `sdm_platform::proxy::resolve`; it must return within a few seconds.
pub type ProxyResolver = fn(&str, Option<&str>) -> ProxyDecision;

impl Manager {
    pub fn set_proxy_resolver(&self, f: ProxyResolver) {
        *self.proxy_resolver.write() = Some(f);
    }

    /// What the resolver decided for `url`, or None when the mode doesn't look proxies up
    /// per URL (or no resolver is set: then the global client's system proxy applies).
    pub(super) fn resolve_proxy(&self, s: &Settings, url: &str) -> Option<ProxyDecision> {
        if !s.proxy_per_url() {
            return None;
        }
        let resolve = (*self.proxy_resolver.read())?;
        let pac = (s.proxy_mode == sdm_proto::proxy::PAC).then(|| s.proxy_pac_url.as_deref().unwrap_or(""));
        // A first lookup may wait on the network: don't stall the other tasks of this
        // runtime thread meanwhile.
        let call = || resolve(url, pac);
        Some(match tokio::runtime::Handle::try_current() {
            Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => tokio::task::block_in_place(call),
            _ => call(),
        })
    }
}

/// The global client's (proxy, direct, HTTP/2).
pub(super) fn global_key(s: &Settings) -> ClientKey {
    (s.manual_proxy(), s.proxy_mode == sdm_proto::proxy::NONE, s.allow_http2)
}

/// The client a download needs: its site profile's proxy ("direct" or a URL) if it has one,
/// else what `resolve` decided (called only then), else the global client's choice.
pub(super) fn client_key(
    s: &Settings,
    profile_proxy: Option<&str>,
    profile_http2: Option<bool>,
    resolve: impl FnOnce() -> Option<ProxyDecision>,
) -> ClientKey {
    let http2 = profile_http2.unwrap_or(s.allow_http2);
    let (proxy, direct) = match profile_proxy {
        Some(x) if x.eq_ignore_ascii_case("direct") => (None, true),
        Some(x) => (Some(x.to_string()), false),
        None => match resolve() {
            Some(d) => match d.first() {
                Some(p) => (Some(p.to_string()), false),
                None => (None, true),
            },
            None => {
                let (p, d, _) = global_key(s);
                (p, d)
            }
        },
    };
    (proxy, direct, http2)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(mode: &str) -> Settings {
        Settings {
            proxy_mode: mode.into(),
            proxy: Some("http://manual:1".into()),
            allow_http2: false,
            ..Default::default()
        }
    }
    fn via(p: &str) -> Option<ProxyDecision> {
        Some(ProxyDecision::Proxies(vec![p.into(), "http://second:2".into()]))
    }
    fn never() -> Option<ProxyDecision> {
        panic!("a profile's own proxy needs no lookup")
    }

    #[test]
    fn global_keys_follow_the_mode() {
        assert_eq!(global_key(&settings("manual")), (Some("http://manual:1".into()), false, false));
        assert_eq!(global_key(&settings("none")), (None, true, false));
        // auto / pac: no manual proxy; reqwest's system proxy if no resolver is set.
        assert_eq!(global_key(&settings("auto")), (None, false, false));
        assert_eq!(global_key(&settings("pac")), (None, false, false));
    }

    #[test]
    fn resolver_decisions_pick_the_client() {
        let s = settings("auto");
        assert_eq!(client_key(&s, None, None, || via("http://pac:8080")), (Some("http://pac:8080".into()), false, false));
        assert_eq!(client_key(&s, None, None, || Some(ProxyDecision::Direct)), (None, true, false), "direct ignores system proxies");
        assert_eq!(client_key(&s, None, None, || None), global_key(&s));
        assert_eq!(client_key(&settings("manual"), None, Some(true), || None), (Some("http://manual:1".into()), false, true));
    }

    #[test]
    fn site_profiles_win() {
        let s = settings("auto");
        assert_eq!(client_key(&s, Some("DIRECT"), None, never), (None, true, false));
        assert_eq!(client_key(&s, Some("socks5://own:1"), Some(true), never), (Some("socks5://own:1".into()), false, true));
        // A profile without a proxy follows the lookup.
        assert_eq!(client_key(&s, None, Some(true), || via("http://pac:8080")), (Some("http://pac:8080".into()), false, true));
    }
}
