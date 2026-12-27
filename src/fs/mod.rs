//! Web `File` / `Blob` classes. The node:fs helper functions that used
//! to live here were removed: filesystem access is downstream's
//! `node:fs` (or a future alloy-ts/fs), not net's surface.

pub mod blob;
pub mod file;

pub use blob::*;
pub use file::*;

#[cfg(unix)]
pub mod rooted;
#[cfg(windows)]
pub mod rooted_windows;
#[cfg(not(any(unix, windows)))]
pub mod rooted_unsupported;

#[cfg(unix)]
pub use rooted::*;
#[cfg(windows)]
pub use rooted_windows::*;
#[cfg(not(any(unix, windows)))]
pub use rooted_unsupported::*;
