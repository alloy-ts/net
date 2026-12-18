//! Web `File` / `Blob` classes. The node:fs helper functions that used
//! to live here were removed: filesystem access is downstream's
//! `node:fs` (or a future alloy-ts/fs), not net's surface.

pub mod blob;
pub mod file;

pub use blob::*;
pub use file::*;
