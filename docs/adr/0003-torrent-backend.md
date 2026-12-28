# ADR-0003: Torrent backend

**Status:** accepted, 2026-12-05
**Context:** [docs/TORRENT_AND_BOOST.md](../TORRENT_AND_BOOST.md) §2 and §5 step 1 (ROADMAP 8.1). The user chose libtorrent-rasterbar in its own process, pending this spike.


## Spike

libtorrent-rasterbar **2.1.3** (the current 2.1 release) was built for Windows x64 with vcpkg and linked into a Rust binary through a thin `cxx` bridge written for SDM (`apps/sdm-torrent/cpp/lt_bridge.{h,cpp}` + `src/ffi.rs`). The stale `libtorrent-sys` crate (2022) was not used.

Machine: Windows 11, 16 logical cores, Visual Studio 2026 (MSVC 14.51), Rust 1.97.

### Build

| Step | Time |
|---|---|
| vcpkg clone + bootstrap | ~1 min |
| `vcpkg install libtorrent[core]` (69 ports: Boost 1.92 parts, OpenSSL 3.5.10, libtorrent 2.1.3), release-only static triplet | **32 min** wall |
| of which OpenSSL | 8.7 min |
| of which libtorrent | 12 min |
| Bridge (`lt_bridge.cpp`) + sidecar, debug, after a change | ~40 s |
| Sidecar release build (thin LTO), from warm deps | 70 s |

The first vcpkg attempt hung for 20 minutes in 7-Zip while unpacking vcpkg's own CMake download (0 % CPU); killing it and rerunning worked. vcpkg keeps a binary cache in `%LOCALAPPDATA%\vcpkg\archives`, so a second install on the same machine takes minutes.

### Size and memory (release build)

| | Value | Budget |
|---|---|---|
| `sdm-torrent.exe` | **9.4 MiB** (9,862,144 bytes), libtorrent + OpenSSL + Boost linked statically | ≤ 12 MB |
| Idle (session up, no torrents, DHT off) | working set 20.5 MiB, **private 3.6 MiB** | |
| 50 small torrents added and seeding | working set 21.4 MiB, **private 4.6 MiB** | |
| Idle with DHT, UPnP and NAT-PMP on, real network, after 60 s | working set 14.2 MiB, private 3.8 MiB | |

Measured with `K32GetProcessMemoryInfo` inside the sidecar (`session_status` reports it). The 50-torrent numbers come from `cargo test --release -p sdm-torrent-sidecar --test swarm spike -- --ignored --nocapture`.

### Features confirmed

| Feature | How it was confirmed |
|---|---|
| Encryption, "prefer" (`out_enc_policy` = `in_enc_policy` = `pe_enabled`, `allowed_enc_level` = both) | Test: two sidecars connect **encrypted** (peer flag `rc4_encrypted`/`plaintext_encrypted`). |
| uTP and TCP | Test: the same connection runs over **uTP**; the kill/resume test runs TCP-only. |
| Web seeds (BEP 19), from the torrent and added by the user | Tests: a download with no peers completes from `sdm-testserver` alone; a 512 KiB/s seed plus an HTTP mirror finishes in ~1 s instead of ~10–13 s. |
| DHT | Real network, default settings: 52 nodes after 10 s, 61 after 60 s. |
| UPnP and NAT-PMP/PCP | Real network: both search and send mapping requests on every interface (log: `portmap_log`). This network's gateway answered neither, so no mapping was confirmed end to end. |
| Resume data, no full recheck | Test: the sidecar is killed mid-download and restarted; the torrent goes `checking_resume` → `downloading` with its progress intact and never enters `checking_files`. |
| Private torrents (BEP 27) | Test: no extra trackers are added; libtorrent itself keeps DHT/PEX/LSD off for them. |

## Decision

**Use libtorrent-rasterbar 2.1 in its own process, `sdm-torrent.exe`, behind the `TorrentBackend` trait.**

- Every number is inside the budget: 9.4 MiB on disk, ~4 MiB private memory with 50 torrents.
- Encryption, uTP and web seeds, which Speed Boost needs, all work.
- The sidecar only runs while a torrent is active, so `sdm.exe` stays as it is.

## How it is built

`apps/sdm-torrent/build.rs` looks for a vcpkg-style install (`include/`, `lib/`, `share/libtorrentrasterbar/`) in this order:
1. `SDM_LIBTORRENT_DIR` (for example `…\vcpkg\installed\x64-windows-static-md-rel`);
2. `%VCPKG_ROOT%\installed\<triplet>`, then `%LOCALAPPDATA%\sdm-build\vcpkg\installed\<triplet>`, for `x64-windows-static-md-rel` and `x64-windows-static-md`.

It compiles the bridge with the compile definitions libtorrent's CMake package exports (so both sides agree on the ABI) and links every static library in `lib/`.

**Without libtorrent**, the sidecar still builds: it answers every request with `unavailable`, its tests are ignored, and cargo prints one warning. `cargo build --workspace` keeps working on machines without the C++ toolchain. `SDM_TORRENT_STUB=1` forces this.

### Fresh machine

Prerequisites: Visual Studio 2022 or later with "Desktop development with C++", Git, Rust (MSVC toolchain). CMake and 7-Zip are fetched by vcpkg.

```powershell
git clone https://github.com/microsoft/vcpkg $env:LOCALAPPDATA\sdm-build\vcpkg
& $env:LOCALAPPDATA\sdm-build\vcpkg\bootstrap-vcpkg.bat -disableMetrics
# release-only, static libraries, dynamic CRT (matches Rust's default /MD)
New-Item -ItemType Directory -Force $env:LOCALAPPDATA\sdm-build\triplets
Set-Content $env:LOCALAPPDATA\sdm-build\triplets\x64-windows-static-md-rel.cmake @'
set(VCPKG_TARGET_ARCHITECTURE x64)
set(VCPKG_CRT_LINKAGE dynamic)
set(VCPKG_LIBRARY_LINKAGE static)
set(VCPKG_BUILD_TYPE release)
'@
& $env:LOCALAPPDATA\sdm-build\vcpkg\vcpkg.exe install "libtorrent[core]:x64-windows-static-md-rel" `
    --overlay-triplets=$env:LOCALAPPDATA\sdm-build\triplets --disable-metrics   # ~30 min
cargo build -p sdm-torrent-sidecar --release   # target\release\sdm-torrent.exe
cargo test -p sdm-torrent -p sdm-torrent-sidecar
```

`libtorrent[core]` leaves out WebTorrent (WebRTC, libdatachannel), which SDM doesn't need.

## Consequences

- **Runtime DLLs.** The sidecar uses the dynamic MSVC runtime, like SDM's Rust binaries, but as C++ it also needs `MSVCP140.dll` and `VCRUNTIME140_1.dll` (the other SDM binaries need only `VCRUNTIME140.dll`). The installer must either ship them next to `sdm-torrent.exe` (Microsoft allows app-local copies) or install the VC++ 2015–2022 redistributable. The alternative is a fully static CRT for all of SDM (`+crt-static` and the `x64-windows-static` triplet). **Open decision.**
- **Build time.** A clean machine needs ~30 minutes once for vcpkg; CI should cache `%LOCALAPPDATA%\vcpkg\archives` (or the `installed` folder).
- **libtorrent's "prefer" encryption.** With `pe_enabled`, libtorrent tries encryption first only for peers known to support it (PEX flag, or peers added with `connect_peer`) and alternates after a failed attempt; unknown peers get plain text first. That's how qBittorrent behaves too. Peers SDM passes in (`AddTorrent.peers`, `connect_peer`) are added with that hint, so they get the encrypted attempt. The "why is it slow" diagnosis suggests "require encryption" when plain peers are much slower than encrypted ones.
- **Listen port.** libtorrent opens one socket per interface; with port 0 each gets its own port. The sidecar therefore picks one random port in 20000–48999 that is free for TCP *and* UDP (Hyper-V/WSL reserve UDP ranges that a TCP-only probe misses), and keeps it in the data folder.
- **Finished means on disk.** libtorrent reports a torrent finished before its writes are flushed. The sidecar flushes and closes the files first and only then sends `finished` (and sets `complete_on_disk`), so extract/scan/move see complete files.
- The `TorrentBackend` trait and the data types in `crates/sdm-torrent` don't mention libtorrent, so a librqbit backend could be added later as another implementation.
