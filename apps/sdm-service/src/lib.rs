//! The service's parts as a library, so the `sdm` binary and tests elsewhere (e.g. the
//! end-to-end tests of `sdm-mcp`) use the real JSON-RPC dispatch, not a copy of it.

#[cfg(windows)]
pub mod install;
pub mod preview;
pub mod rpc;
pub mod toast;
#[cfg(windows)]
pub mod tray;
pub mod update;
pub mod web;
