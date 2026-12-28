//! PAC lookups through WinHTTP against a PAC script served locally. The user's own Windows
//! proxy settings are only read, never changed.

use sdm_platform::proxy::{ProxyDecision, resolve};
use sdm_testserver::Server;

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn a_pac_script_picks_the_proxy_per_host() {
    let pac_server = Server::start().await;
    let proxy = Server::start().await;
    let pac = pac_server.url(&format!("/proxy.pac?proxy={}", proxy.addr));
    // WinHTTP downloads the script itself, so run it off the runtime threads.
    let (via, sub, other) = tokio::task::spawn_blocking(move || {
        (
            resolve("http://proxied.test/x", Some(&pac)),
            resolve("https://dl.proxied.test/file.zip", Some(&pac)),
            resolve("http://elsewhere.test/x", Some(&pac)),
        )
    })
    .await
    .unwrap();
    assert_eq!(via, ProxyDecision::Proxies(vec![format!("http://{}", proxy.addr)]));
    assert_eq!(sub, via, "sub-domains too");
    assert_eq!(other, ProxyDecision::Direct);
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn an_unreachable_pac_script_means_direct() {
    // A port nothing listens on: WinHTTP fails fast; the lookup must not hang.
    let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let pac = format!("http://{dead}/proxy.pac");
    let start = std::time::Instant::now();
    let d = tokio::task::spawn_blocking(move || resolve("http://proxied.test/x", Some(&pac))).await.unwrap();
    assert_eq!(d, ProxyDecision::Direct);
    assert!(start.elapsed() <= sdm_platform::proxy::LOOKUP_TIMEOUT + std::time::Duration::from_secs(2));
}

#[test]
fn reading_windows_settings_does_not_fail() {
    // Whatever the machine has set; just make sure the call works and lookups return.
    let _ = sdm_platform::proxy::windows_settings();
    let _ = resolve("not a url", None);
    #[cfg(not(windows))]
    assert_eq!(resolve("http://proxied.test/x", Some("http://127.0.0.1:1/p.pac")), ProxyDecision::Direct);
}
