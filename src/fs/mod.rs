//! Web `File` / `Blob` classes. The node:fs helper functions that used
//! to live here were removed: filesystem access is downstream's
//! `node:fs` (or a future alloy-ts/fs), not net's surface.

pub mod blob;
pub mod file;

pub use blob::*;
pub use file::*;

#[cfg(unix)]
pub mod rooted;
#[cfg(not(unix))]
pub mod rooted_unsupported;

#[cfg(unix)]
pub use rooted::*;
#[cfg(not(unix))]
pub use rooted_unsupported::*;
