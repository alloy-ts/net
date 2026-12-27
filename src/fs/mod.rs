//! Web `File` / `Blob` classes and rooted filesystem capability.
//!
//! The legacy `File` remains path-based for compatibility. New code that
//! needs a confined filesystem authority should use `RootDir`; it is a
//! separate capability and does not silently change legacy File semantics.

pub mod blob;
pub mod file;
pub mod root;

pub use blob::*;
pub use file::*;
pub use root::*;
