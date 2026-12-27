//! Rooted, descriptor-relative filesystem capability.
//!
//! The root directory is opened once. Every subsequent operation walks
//! relative components with openat(O_DIRECTORY | O_NOFOLLOW) and opens
//! the leaf with O_NOFOLLOW; no operation re-resolves an absolute path.
//! This module is Unix-only until an equivalent handle-relative Windows
//! implementation is available.

use napi::bindgen_prelude::*;
use napi_derive::napi;
use std::ffi::CString;
use std::fs::File as StdFile;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

fn invalid_path() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "path must be a non-empty relative path without dot, parent, empty, or backslash components")
}

fn components(path: &str) -> io::Result<Vec<&str>> {
    if path.is_empty() || path.starts_with('/') || path.contains('\\') || path.contains('\0') {
        return Err(invalid_path());
    }
    let parts: Vec<_> = path.split('/').collect();
    if parts.iter().any(|part| part.is_empty() || *part == "." || *part == "..") {
        return Err(invalid_path());
    }
    Ok(parts)
}

fn c_name(name: &str) -> io::Result<CString> {
    CString::new(name).map_err(|_| invalid_path())
}

fn from_fd(fd: libc::c_int) -> io::Result<StdFile> {
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful openat call returns a newly-owned descriptor.
    Ok(unsafe { StdFile::from_raw_fd(fd) })
}

#[derive(Clone)]
struct Root {
    directory: Arc<StdFile>,
}

impl Root {
    fn open(root: &str) -> io::Result<Self> {
        if !Path::new(root).is_absolute() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "filesystem root must be an absolute path"));
        }
        let directory = StdFile::open(root)?;
        if !directory.metadata()?.is_dir() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "filesystem root must be a directory"));
        }
        Ok(Self { directory: Arc::new(directory) })
    }

    fn parent(&self, path: &str) -> io::Result<(StdFile, CString)> {
        let parts = components(path)?;
        let mut current = self.directory.try_clone()?;
        for component in &parts[..parts.len() - 1] {
            let name = c_name(component)?;
            // SAFETY: current is a live directory descriptor and name is NUL-free.
            // O_NOFOLLOW and O_DIRECTORY prevent symlink traversal at each step.
            let fd = unsafe {
                libc::openat(
                    current.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            current = from_fd(fd)?;
        }
        Ok((current, c_name(parts[parts.len() - 1])?))
    }

    fn open_read(&self, path: &str) -> io::Result<StdFile> {
        let (parent, name) = self.parent(path)?;
        // O_NONBLOCK avoids hanging if an attacker places a FIFO in the tree.
        // SAFETY: parent is a live directory descriptor and name is NUL-free.
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
            )
        };
        let file = from_fd(fd)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "only regular files are accessible"));
        }
        Ok(file)
    }

    fn read_file(&self, path: &str) -> io::Result<Vec<u8>> {
        const MAX_ROOT_READ_BYTES: u64 = 16 * 1024 * 1024;
        let file = self.open_read(path)?;
        let size = file.metadata()?.len();
        if size > MAX_ROOT_READ_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "buffered RootedFs.read is limited to 16 MiB; use RootedFile range/stream access"));
        }

        // Metadata is only a snapshot: another writer can grow the same
        // inode after the size check. Read at most limit + 1 and reject if
        // the extra byte exists, so concurrent growth cannot bypass the cap.
        let mut bytes = Vec::with_capacity(size.min(MAX_ROOT_READ_BYTES) as usize);
        file.take(MAX_ROOT_READ_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_ROOT_READ_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "buffered RootedFs.read is limited to 16 MiB; use RootedFile range/stream access"));
        }
        Ok(bytes)
    }

    /// Replace a leaf atomically using a newly-created regular temporary file.
    /// This avoids opening an existing leaf (which could be a device node) and
    /// renameat replaces a symlink itself rather than following its target.
    fn write_file(&self, path: &str, bytes: &[u8]) -> io::Result<()> {
        let (parent, destination) = self.parent(path)?;
        let mut temp_name = None;
        let mut temp_file = None;
        for _ in 0..32 {
            let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let candidate = c_name(&format!(".alloy-net-tmp-{}-{id}", std::process::id()))?;
            // SAFETY: parent is a live directory descriptor and candidate is NUL-free.
            let fd = unsafe {
                libc::openat(
                    parent.as_raw_fd(),
                    candidate.as_ptr(),
                    libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    0o600 as libc::c_uint,
                )
            };
            if fd >= 0 {
                temp_name = Some(candidate);
                temp_file = Some(from_fd(fd)?);
                break;
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(error);
            }
        }
        let temp_name = temp_name.ok_or_else(|| io::Error::new(io::ErrorKind::AlreadyExists, "could not allocate a temporary file"))?;
        let mut temp_file = temp_file.expect("temporary name and file are set together");

        let write_result = temp_file.write_all(bytes).and_then(|_| temp_file.sync_all());
        drop(temp_file);
        if let Err(error) = write_result {
            // SAFETY: remove only the temporary directory entry we created.
            unsafe { libc::unlinkat(parent.as_raw_fd(), temp_name.as_ptr(), 0) };
            return Err(error);
        }

        // SAFETY: both names are NUL-free and scoped to the open parent directory.
        let result = unsafe {
            libc::renameat(parent.as_raw_fd(), temp_name.as_ptr(), parent.as_raw_fd(), destination.as_ptr())
        };
        if result != 0 {
            let error = io::Error::last_os_error();
            // SAFETY: remove only the temporary directory entry we created.
            unsafe { libc::unlinkat(parent.as_raw_fd(), temp_name.as_ptr(), 0) };
            return Err(error);
        }
        Ok(())
    }

    fn exists(&self, path: &str) -> io::Result<bool> {
        match self.open_read(path) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn size(&self, path: &str) -> io::Result<u64> {
        Ok(self.open_read(path)?.metadata()?.len())
    }

    /// Remove the named directory entry without following it. Directories
    /// must be empty; recursive deletion is intentionally not exposed.
    fn delete(&self, path: &str) -> io::Result<()> {
        let (parent, name) = self.parent(path)?;
        // SAFETY: unlinkat removes the leaf entry itself and never follows a symlink.
        let result = unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), 0) };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

fn napi_error(error: impl std::fmt::Display) -> napi::Error {
    napi::Error::from_reason(format!("rooted filesystem operation failed: {error}"))
}

/// Explicit filesystem authority rooted at a directory.
///
/// Constructing this object grants access to the selected root. All method
/// paths are relative to that root; absolute paths, traversal, and symlinks
/// are rejected. The root directory itself is selected using ambient process
/// authority at construction time, so callers must only pass trusted roots.
#[napi(namespace = "net")]
pub struct RootedFs {
    root: Root,
    root_path: String,
}

#[napi(namespace = "net")]
impl RootedFs {
    #[napi(constructor)]
    pub fn new(root_path: String) -> napi::Result<Self> {
        Root::open(&root_path).map(|root| Self { root, root_path }).map_err(napi_error)
    }

    /// Original absolute root path, used only to map file: URIs into this capability.
    #[napi(getter, js_name = "rootPath")]
    pub fn root_path(&self) -> String { self.root_path.clone() }

    /// Open a regular file once and retain its handle for lazy metadata/range reads.
    #[napi]
    pub async fn open(&self, path: String) -> napi::Result<RootedFile> {
        let root = self.root.clone();
        let file = tokio::task::spawn_blocking(move || root.open_read(&path))
            .await.map_err(napi_error)?.map_err(napi_error)?;
        Ok(RootedFile { file: Mutex::new(Some(Arc::new(file))), closed: Arc::new(AtomicBool::new(false)) })
    }

    /// Read a regular file beneath the granted root.
    #[napi]
    pub async fn read(&self, path: String) -> napi::Result<Buffer> {
        let root = self.root.clone();
        let bytes = tokio::task::spawn_blocking(move || root.read_file(&path))
            .await.map_err(napi_error)?.map_err(napi_error)?;
        Ok(bytes.into())
    }

    /// Atomically replace a regular file beneath the granted root.
    /// Parent directories must already exist; the new file has mode 0600.
    #[napi]
    pub async fn write(&self, path: String, data: Either<String, Buffer>) -> napi::Result<u32> {
        let bytes = match data {
            Either::A(value) => value.into_bytes(),
            Either::B(value) => value.to_vec(),
        };
        let length = u32::try_from(bytes.len())
            .map_err(|_| napi::Error::from_reason("write exceeds the 4 GiB API limit"))?;
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || root.write_file(&path, &bytes))
            .await.map_err(napi_error)?.map_err(napi_error)?;
        Ok(length)
    }

    /// Return false only for a missing file. Symlinks and non-regular files error.
    #[napi]
    pub async fn exists(&self, path: String) -> napi::Result<bool> {
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || root.exists(&path))
            .await.map_err(napi_error)?.map_err(napi_error)
    }

    /// Return the size of a regular file beneath the granted root.
    #[napi]
    pub async fn size(&self, path: String) -> napi::Result<f64> {
        let root = self.root.clone();
        let size = tokio::task::spawn_blocking(move || root.size(&path))
            .await.map_err(napi_error)?.map_err(napi_error)?;
        if size > 9_007_199_254_740_991 {
            return Err(napi::Error::from_reason("file size exceeds JavaScript safe integer range"));
        }
        Ok(size as f64)
    }

    /// Delete a file or symlink entry. Directories are not removed.
    #[napi]
    pub async fn delete(&self, path: String) -> napi::Result<()> {
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || root.delete(&path))
            .await.map_err(napi_error)?.map_err(napi_error)
    }

    /// Stream a regular file in bounded 64 KiB chunks.
    #[napi]
    pub fn stream<'env>(&self, path: String, env: &'env Env) -> napi::Result<ReadableStream<'env, Buffer>> {
        use futures::StreamExt;
        use tokio::io::AsyncReadExt;

        let root = self.root.clone();
        let stream = futures::stream::try_unfold(
            (None::<tokio::fs::File>, root, path),
            |(file, root, path)| async move {
                let mut file = match file {
                    Some(file) => file,
                    None => {
                        let path_for_open = path.clone();
                        let root_for_open = root.clone();
                        let opened = tokio::task::spawn_blocking(move || root_for_open.open_read(&path_for_open))
                            .await.map_err(napi_error)?.map_err(napi_error)?;
                        tokio::fs::File::from_std(opened)
                    }
                };
                let mut bytes = vec![0; 65536];
                let count = file.read(&mut bytes).await.map_err(napi_error)?;
                if count == 0 {
                    return Ok(None);
                }
                bytes.truncate(count);
                Ok(Some((Buffer::from(bytes), (Some(file), root, path))))
            },
        ).boxed();
        ReadableStream::new(env, stream)
    }
}


/// An opened file pinned to the identity selected by RootedFs.open().
#[napi(namespace = "net")]
pub struct RootedFile {
    file: Mutex<Option<Arc<StdFile>>>,
    closed: Arc<AtomicBool>,
}

#[napi(namespace = "net")]
impl RootedFile {
    #[napi(getter)]
    pub fn size(&self) -> napi::Result<f64> {
        if self.closed.load(Ordering::Acquire) { return Err(napi::Error::from_reason("RootedFile is closed")); }
        let file = self.file.lock().unwrap_or_else(|e| e.into_inner()).as_ref().cloned()
            .ok_or_else(|| napi::Error::from_reason("RootedFile is closed"))?;
        let size = file.metadata().map_err(napi_error)?.len();
        if size > 9_007_199_254_740_991 { return Err(napi::Error::from_reason("file size exceeds JavaScript safe integer range")); }
        Ok(size as f64)
    }
    #[napi]
    pub fn close(&self) -> napi::Result<()> {
        self.closed.store(true, Ordering::Release);
        self.file.lock().unwrap_or_else(|e| e.into_inner()).take();
        Ok(())
    }

    /// Read a bounded half-open byte range from the already-open file handle.
    #[napi(js_name = "readRange")]
    pub async fn read_range(&self, start: f64, end: f64) -> napi::Result<Buffer> {
        if !start.is_finite() || !end.is_finite() || start < 0.0 || end < start
            || start.fract() != 0.0 || end.fract() != 0.0 || start > 9_007_199_254_740_991.0 || end > 9_007_199_254_740_991.0 {
            return Err(napi::Error::from_reason("invalid byte range"));
        }
        if self.closed.load(Ordering::Acquire) { return Err(napi::Error::from_reason("RootedFile is closed")); }
        let start = start as u64;
        let end = end as u64;
        let file = self.file.lock().unwrap_or_else(|e| e.into_inner()).as_ref().cloned()
            .ok_or_else(|| napi::Error::from_reason("RootedFile is closed"))?;
        let bytes = tokio::task::spawn_blocking(move || {
            use std::os::unix::fs::FileExt;
            let size = file.metadata()?.len();
            if end > size { return Err(io::Error::new(io::ErrorKind::InvalidInput, "range exceeds file size")); }
            let length = usize::try_from(end - start).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "range too large"))?;
            if length > 8 * 1024 * 1024 { return Err(io::Error::new(io::ErrorKind::InvalidInput, "single range read is limited to 8 MiB")); }
            let mut out = vec![0; length];
            let mut offset = 0;
            while offset < length {
                let count = file.read_at(&mut out[offset..], start + offset as u64)?;
                if count == 0 { return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "file changed during range read")); }
                offset += count;
            }
            Ok(out)
        }).await.map_err(napi_error)?.map_err(napi_error)?;
        Ok(bytes.into())
    }

    /// Stream from the pinned file handle in bounded 64 KiB chunks.
    #[napi]
    pub fn stream<'env>(&self, env: &'env Env) -> napi::Result<ReadableStream<'env, Buffer>> {
        use futures::StreamExt;
        if self.closed.load(Ordering::Acquire) { return Err(napi::Error::from_reason("RootedFile is closed")); }
        let file = self.file.lock().unwrap_or_else(|e| e.into_inner()).as_ref().cloned()
            .ok_or_else(|| napi::Error::from_reason("RootedFile is closed"))?;
        let closed = self.closed.clone();
        let size = file.metadata().map_err(napi_error)?.len();
        let stream = futures::stream::try_unfold((file, closed, 0u64, size), |(file, closed, offset, size)| async move {
            if closed.load(Ordering::Acquire) { return Err(napi::Error::from_reason("RootedFile is closed")); }
            if offset >= size { return Ok(None); }
            let file_for_read = file.clone();
            let bytes = tokio::task::spawn_blocking(move || {
                use std::os::unix::fs::FileExt;
                let wanted = (size - offset).min(65536) as usize;
                let mut out = vec![0; wanted];
                let count = file_for_read.read_at(&mut out, offset)?;
                if count == 0 { return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "file changed during stream")); }
                out.truncate(count);
                Ok::<_, io::Error>(out)
            }).await.map_err(napi_error)?.map_err(napi_error)?;
            let next = offset + bytes.len() as u64;
            Ok(Some((Buffer::from(bytes), (file, closed, next, size))))
        }).boxed();
        ReadableStream::new(env, stream)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

    fn temp_dir() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "alloy-net-rooted-fs-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        path
    }

    #[test]
    fn root_grant_requires_an_absolute_directory_path() {
        assert!(Root::open(".").is_err());
        let file_path = std::env::temp_dir().join(format!("alloy-net-not-dir-{}", std::process::id()));
        std::fs::write(&file_path, b"file").unwrap();
        assert!(Root::open(file_path.to_str().unwrap()).is_err());
        std::fs::remove_file(file_path).unwrap();
    }

    #[test]
    fn rejects_absolute_traversal_and_ambiguous_components() {
        for path in ["", "/etc/passwd", "../secret", "a/../secret", "./secret", "a//b", "a/", "a\\b"] {
            assert!(components(path).is_err(), "accepted {path:?}");
        }
        assert_eq!(components("nested/file.txt").unwrap(), vec!["nested", "file.txt"]);
    }

    #[test]
    fn reads_writes_sizes_and_deletes_only_inside_root() {
        let root_path = temp_dir();
        std::fs::create_dir(root_path.join("nested")).unwrap();
        let root = Root::open(root_path.to_str().unwrap()).unwrap();
        root.write_file("nested/data.txt", b"inside").unwrap();
        assert_eq!(root.read_file("nested/data.txt").unwrap(), b"inside");
        assert_eq!(root.size("nested/data.txt").unwrap(), 6);
        assert!(root.exists("nested/data.txt").unwrap());
        root.delete("nested/data.txt").unwrap();
        assert!(!root.exists("nested/data.txt").unwrap());
        std::fs::remove_dir_all(root_path).unwrap();
    }

    #[test]
    fn whole_file_read_rejects_content_over_16_mib() {
        const LIMIT: usize = 16 * 1024 * 1024;
        let root_path = temp_dir();
        std::fs::write(root_path.join("large.bin"), vec![0u8; LIMIT + 1]).unwrap();
        let root = Root::open(root_path.to_str().unwrap()).unwrap();

        let error = root.read_file("large.bin").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("16 MiB"));

        std::fs::remove_dir_all(root_path).unwrap();
    }

    #[test]
    fn rejects_leaf_and_parent_symlink_escapes() {
        let root_path = temp_dir();
        let outside_path = temp_dir();
        std::fs::write(outside_path.join("secret.txt"), b"secret").unwrap();
        symlink(outside_path.join("secret.txt"), root_path.join("leaf-link")).unwrap();
        symlink(&outside_path, root_path.join("parent-link")).unwrap();
        let root = Root::open(root_path.to_str().unwrap()).unwrap();
        assert!(root.read_file("leaf-link").is_err());
        assert!(root.read_file("parent-link/secret.txt").is_err());
        assert!(root.write_file("parent-link/overwrite.txt", b"bad").is_err());
        assert!(!outside_path.join("overwrite.txt").exists());
        std::fs::remove_dir_all(root_path).unwrap();
        std::fs::remove_dir_all(outside_path).unwrap();
    }

    #[test]
    fn atomic_write_replaces_symlink_not_its_target() {
        let root_path = temp_dir();
        let outside_path = temp_dir();
        let outside_file = outside_path.join("secret.txt");
        std::fs::write(&outside_file, b"secret").unwrap();
        symlink(&outside_file, root_path.join("link.txt")).unwrap();
        let root = Root::open(root_path.to_str().unwrap()).unwrap();
        root.write_file("link.txt", b"safe").unwrap();
        assert_eq!(std::fs::read(&outside_file).unwrap(), b"secret");
        assert_eq!(std::fs::read(root_path.join("link.txt")).unwrap(), b"safe");
        std::fs::remove_dir_all(root_path).unwrap();
        std::fs::remove_dir_all(outside_path).unwrap();
    }

    #[test]
    fn delete_unlinks_symlink_without_deleting_target() {
        let root_path = temp_dir();
        let outside_path = temp_dir();
        let outside_file = outside_path.join("secret.txt");
        std::fs::write(&outside_file, b"secret").unwrap();
        symlink(&outside_file, root_path.join("link.txt")).unwrap();
        let root = Root::open(root_path.to_str().unwrap()).unwrap();
        root.delete("link.txt").unwrap();
        assert!(outside_file.exists());
        assert!(!root_path.join("link.txt").exists());
        std::fs::remove_dir_all(root_path).unwrap();
        std::fs::remove_dir_all(outside_path).unwrap();
    }

    #[test]
    fn concurrent_leaf_symlink_swaps_never_read_outside_target() {
        let root_path = temp_dir();
        let outside_path = temp_dir();
        let outside_file = outside_path.join("secret.txt");
        std::fs::write(&outside_file, b"secret").unwrap();
        std::fs::write(root_path.join("victim"), b"safe").unwrap();
        let root = Root::open(root_path.to_str().unwrap()).unwrap();
        let mutator_root = root_path.clone();
        let mutator_outside = outside_file.clone();
        let mutator = std::thread::spawn(move || {
            for _ in 0..500 {
                let victim = mutator_root.join("victim");
                let _ = std::fs::remove_file(&victim);
                symlink(&mutator_outside, &victim).unwrap();
                std::fs::remove_file(&victim).unwrap();
                std::fs::write(&victim, b"safe").unwrap();
            }
        });

        for _ in 0..1000 {
            match root.read_file("victim") {
                // The writer opens with truncate before writing the new
                // contents, so an empty read is a valid race outcome. The
                // security invariant is that the outside secret is never read.
                Ok(bytes) => assert!(bytes.is_empty() || bytes == b"safe"),
                Err(error)
                    if error.kind() == io::ErrorKind::NotFound
                        || error.kind() == io::ErrorKind::PermissionDenied
                        || error.raw_os_error() == Some(libc::ELOOP) => {}
                Err(error) => panic!("unexpected read error during symlink swap: {error}"),
            }
        }
        mutator.join().unwrap();
        assert_eq!(std::fs::read(&outside_file).unwrap(), b"secret");
        std::fs::remove_dir_all(root_path).unwrap();
        std::fs::remove_dir_all(outside_path).unwrap();
    }

    #[test]
    fn directory_delete_is_not_recursive() {
        let root_path = temp_dir();
        std::fs::create_dir(root_path.join("directory")).unwrap();
        std::fs::write(root_path.join("directory/file.txt"), b"x").unwrap();
        let root = Root::open(root_path.to_str().unwrap()).unwrap();
        assert!(root.delete("directory").is_err());
        assert_eq!(std::fs::read(root_path.join("directory/file.txt")).unwrap(), b"x");
        std::fs::remove_dir_all(root_path).unwrap();
    }

    #[test]
    fn root_handle_remains_bound_after_root_path_is_renamed() {
        let parent = temp_dir();
        let original = parent.join("root");
        let renamed = parent.join("renamed");
        std::fs::create_dir(&original).unwrap();
        std::fs::write(original.join("data.txt"), b"bound").unwrap();
        let root = Root::open(original.to_str().unwrap()).unwrap();
        std::fs::rename(&original, &renamed).unwrap();
        assert_eq!(root.read_file("data.txt").unwrap(), b"bound");
        std::fs::remove_dir_all(parent).unwrap();
    }
}
