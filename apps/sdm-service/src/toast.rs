//! Notification buttons (UI redesign R7, §3.12): Open and Show in folder on "Download
//! complete", Retry on "Download failed".
//!
//! Each button is an `sdm-toast:<token>` address. A click makes Windows start
//! `sdm.exe "sdm-toast:<token>"`, which hands it to the running service (`toast.activate`),
//! so the buttons work with no SDM window open. Tokens are random and kept in memory only:
//! a web page can't forge a click (it can't know a token), and a toast left over from
//! before a restart just opens SDM.

use sdm_platform::shell::TOAST_SCHEME;
use sdm_proto::DownloadId;
use std::collections::VecDeque;
use std::sync::Mutex;

/// Tokens remembered (the newest; Action Center keeps only a few dozen toasts anyway).
const KEEP: usize = 256;

/// What a notification click does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastAction {
    /// Open the finished file with its default program.
    Open(DownloadId),
    /// Show the file selected in Explorer.
    Reveal(DownloadId),
    /// Start a failed download again.
    Retry(DownloadId),
    /// Bring up SDM's window.
    Show,
}

#[derive(Default)]
pub struct Toasts {
    issued: Mutex<VecDeque<(String, ToastAction)>>,
}

impl Toasts {
    /// A new address that performs `a` when opened.
    pub fn uri(&self, a: ToastAction) -> String {
        let token = crate::web::new_token();
        let mut issued = self.issued.lock().unwrap_or_else(|e| e.into_inner());
        if issued.len() == KEEP {
            issued.pop_front();
        }
        issued.push_back((token.clone(), a));
        format!("{TOAST_SCHEME}:{token}")
    }

    /// The action behind an address this service gave out, if it still remembers it.
    pub fn resolve(&self, uri: &str) -> Option<ToastAction> {
        let token = token_of(uri)?;
        self.issued.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(t, _)| t == token).map(|(_, a)| *a)
    }
}

/// Whether a command-line argument is a notification click.
pub fn is_toast_uri(arg: &str) -> bool {
    token_of(arg).is_some()
}

/// `sdm-toast:abc`, also as `sdm-toast://abc/` (how some launchers pass it) → `abc`.
fn token_of(uri: &str) -> Option<&str> {
    let uri = uri.trim().trim_matches('"');
    let (scheme, rest) = uri.split_once(':')?;
    let token = rest.trim_matches('/');
    (scheme.eq_ignore_ascii_case(TOAST_SCHEME) && !token.is_empty() && token.chars().all(|c| c.is_ascii_alphanumeric())).then_some(token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_map_back_to_actions() {
        let t = Toasts::default();
        let open = t.uri(ToastAction::Open(7));
        let retry = t.uri(ToastAction::Retry(8));
        assert!(open.starts_with("sdm-toast:") && open != retry);
        assert_eq!(t.resolve(&open), Some(ToastAction::Open(7)));
        assert_eq!(t.resolve(&format!("\"{}/\"", retry.replace(':', "://"))), Some(ToastAction::Retry(8)));
        // Unknown, forged or foreign addresses do nothing.
        assert_eq!(t.resolve("sdm-toast:0000"), None);
        assert_eq!(t.resolve("magnet:?xt=urn:btih:abc"), None);
        assert!(is_toast_uri(&open) && !is_toast_uri("https://example.com/a.zip") && !is_toast_uri("sdm-toast:"));
    }

    #[test]
    fn only_the_newest_tokens_are_kept() {
        let t = Toasts::default();
        let first = t.uri(ToastAction::Show);
        for i in 0..KEEP {
            t.uri(ToastAction::Open(i as i64));
        }
        assert_eq!(t.resolve(&first), None);
        assert_eq!(t.issued.lock().unwrap().len(), KEEP);
    }
}
