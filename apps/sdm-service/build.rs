//! Puts the app icon in sdm.exe, so Explorer, pinned shortcuts, "Open with" and the
//! magnet and .torrent file types (whose DefaultIcon points at the exe) show it.
fn main() {
    println!("cargo:rerun-if-changed=../../assets/sdm.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        winresource::WindowsResource::new().set_icon("../../assets/sdm.ico").compile().expect("exe icon");
    }
}
