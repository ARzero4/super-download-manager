//! Finds a static libtorrent-rasterbar 2.1 build (vcpkg layout: `include/`, `lib/`,
//! `share/libtorrentrasterbar/`) and compiles the cxx bridge against it.
//!
//! Search order:
//! 1. `SDM_LIBTORRENT_DIR`: the vcpkg "installed/<triplet>" folder (or any folder with
//!    the same layout).
//! 2. `VCPKG_ROOT/installed/<triplet>`, then
//!    `%LOCALAPPDATA%/sdm-build/vcpkg/installed/<triplet>`, for the triplets
//!    `x64-windows-static-md-rel` and `x64-windows-static-md`.
//!
//! If none is found (or `SDM_TORRENT_STUB=1`), the sidecar is built without libtorrent
//! and answers every request with `unavailable`, so `cargo build --workspace` still
//! works on machines that don't have the C++ dependencies.

use std::path::{Path, PathBuf};

const TRIPLETS: [&str; 2] = ["x64-windows-static-md-rel", "x64-windows-static-md"];

fn usable(root: &Path) -> bool {
    root.join("include/libtorrent/session.hpp").is_file()
        && root.join("lib/torrent-rasterbar.lib").is_file()
}

fn find_libtorrent() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("SDM_LIBTORRENT_DIR") {
        let d = PathBuf::from(d);
        if usable(&d) {
            return Some(d);
        }
        println!(
            "cargo:warning=SDM_LIBTORRENT_DIR={} has no libtorrent build",
            d.display()
        );
        return None;
    }
    let mut roots = Vec::new();
    if let Some(v) = std::env::var_os("VCPKG_ROOT") {
        roots.push(PathBuf::from(v).join("installed"));
    }
    if let Some(l) = std::env::var_os("LOCALAPPDATA") {
        roots.push(PathBuf::from(l).join("sdm-build/vcpkg/installed"));
    }
    let candidates: Vec<PathBuf> = roots
        .iter()
        .flat_map(|r| TRIPLETS.iter().map(move |t| r.join(t)))
        .collect();
    // Watch the candidates so a later vcpkg install is picked up without `cargo clean`.
    for c in &candidates {
        println!(
            "cargo:rerun-if-changed={}",
            c.join("lib/torrent-rasterbar.lib").display()
        );
    }
    candidates.into_iter().find(|d| usable(d))
}

/// The compile definitions libtorrent's CMake package exports, so the bridge sees the
/// same ABI as the library.
fn exported_defines(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let dir = root.join("share/libtorrentrasterbar");
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return out;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        let name = p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        if !name.ends_with("Targets.cmake") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&p) else {
            continue;
        };
        for line in text.lines() {
            let l = line.trim();
            if let Some(rest) = l.strip_prefix("INTERFACE_COMPILE_DEFINITIONS \"") {
                for d in rest.trim_end_matches('"').split(';') {
                    if !d.is_empty() && !d.contains("$<") && !out.iter().any(|x| x == d) {
                        out.push(d.to_string());
                    }
                }
            }
        }
    }
    out
}

fn main() {
    println!("cargo::rustc-check-cfg=cfg(sdm_libtorrent)");
    println!("cargo:rerun-if-env-changed=SDM_LIBTORRENT_DIR");
    println!("cargo:rerun-if-env-changed=VCPKG_ROOT");
    println!("cargo:rerun-if-env-changed=SDM_TORRENT_STUB");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/ffi.rs");
    println!("cargo:rerun-if-changed=cpp/lt_bridge.h");
    println!("cargo:rerun-if-changed=cpp/lt_bridge.cpp");

    let stub = std::env::var("SDM_TORRENT_STUB").is_ok_and(|v| v == "1");
    let target_windows = std::env::var("CARGO_CFG_TARGET_OS").is_ok_and(|v| v == "windows");
    let root = if stub || !target_windows {
        None
    } else {
        find_libtorrent()
    };
    let Some(root) = root else {
        if !stub {
            println!(
                "cargo:warning=libtorrent not found: sdm-torrent is built without torrent support \
                 (set SDM_LIBTORRENT_DIR; see docs/adr/0002-torrent-backend.md)"
            );
        }
        return;
    };
    println!(
        "cargo:rerun-if-changed={}",
        root.join("lib/torrent-rasterbar.lib").display()
    );
    println!("cargo:rustc-cfg=sdm_libtorrent");

    let mut b = cxx_build::bridge("src/ffi.rs");
    b.file("cpp/lt_bridge.cpp")
        .include(root.join("include"))
        .std("c++17")
        .flag("/EHsc")
        .flag("/bigobj")
        .flag("/Zc:__cplusplus")
        .flag("/permissive-")
        .warnings(false);
    for d in exported_defines(&root) {
        match d.split_once('=') {
            Some((k, v)) => b.define(k, v),
            None => b.define(&d, None),
        };
    }
    b.compile("sdm_lt_bridge");

    let lib = root.join("lib");
    println!("cargo:rustc-link-search=native={}", lib.display());
    // libtorrent and everything it needs from vcpkg (OpenSSL, the compiled Boost parts).
    let mut libs: Vec<String> = std::fs::read_dir(&lib)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| {
                    let n = e.file_name().to_string_lossy().into_owned();
                    n.strip_suffix(".lib").map(String::from)
                })
                .collect()
        })
        .unwrap_or_default();
    libs.sort();
    for l in libs {
        println!("cargo:rustc-link-lib=static={l}");
    }
    for sys in [
        "ws2_32", "mswsock", "iphlpapi", "crypt32", "advapi32", "user32", "bcrypt", "dbghelp",
    ] {
        println!("cargo:rustc-link-lib=dylib={sys}");
    }
}
