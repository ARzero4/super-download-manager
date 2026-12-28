//! Run the server zoo standalone: `sdm-testserver [PORT]` (default 8787).
#[tokio::main]
async fn main() {
    let port: u16 = std::env::args().nth(1).and_then(|p| p.parse().ok()).unwrap_or(8787);
    let s = sdm_testserver::Server::start_on(([127, 0, 0, 1], port).into()).await;
    println!("sdm-testserver listening on http://{}  (try /f/104857600?throttle=2000000)", s.addr);
    tokio::signal::ctrl_c().await.ok();
}
