//! SDM core: the download manager that the service, CLI and tests embed.

pub mod archive;
pub mod import;
pub mod manager;
pub mod postproc;
pub mod store;

pub use manager::{Duplicate, Manager, ManagerError, default_download_dir};
pub use store::Store;
