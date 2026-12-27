//! Descriptor-relative rooted filesystem capability.
//!
//! The root directory is the authority boundary. Relative paths are walked
//! one component at a time with O_NOFOLLOW and directory file descriptors;
//! operations never canonicalize an untrusted child path and then reopen it.
//!
//! This first implementation is Unix-only. Non-Unix targets expose the same
//! type but fail closed until an equivalent handle-relative backend exists.
//! The configured root itself is trusted configuration and may be a symlink;
//! it is canonicalized once when the capability is created.

use napi::bindgen_prelude::*;
use napi_derive::napi;
use std::io;
use std::path::Path;

#[cfg(unix)]
mod imp {
    use super::*;
    use std::ffi::CString;
    use std::fs::{self, File, OpenOptions};
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::Arc;
    use std::path::PathBuf;

    const DIR_FLAGS: i32 = libc::O_RDONLY | libc::O_CLOEXEC | libc::O_DIRECTORY | libc::O_NOFOLLOW;
    const FILE_FLAGS: i32 = libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;

    /// A cloneable capability rooted at one already-open directory.
    ///
    /// Child paths must be relative. Symlinks in every traversed component
    /// are rejected. The root directory descriptor remains open for the
    /// capability lifetime, so renaming the configured root does not retarget
    /// the capability.
    #[derive(Clone)]
    pub struct RootDir {
        root: Arc<File>,
        display_path: Arc<PathBuf>,
    }

    impl RootDir {
        /// Open a trusted root directory. The root path is configuration,
        /// not request input; child paths are always resolved descriptor-
        /// relative and never against the process working directory.
        pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
            let canonical = fs::canonicalize(path)?;
            let mut options = OpenOptions::new();
            options.read(true).custom_flags(DIR_FLAGS);
            let root = options.open(&canonical)?;
            if !root.metadata()?.is_dir() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "root is not a directory"));
            }
            Ok(Self {
                root: Arc::new(root),
                display_path: Arc::new(canonical),
            })
        }

        /// The canonical path selected when this capability was created.
        /// This is informational only; never use it to authorize child paths.
        pub fn root_path(&self) -> &Path {
            self.display_path.as_path()
        }

        /// Read a regular file beneath this root without following symlinks.
        pub fn read(&self, relative: impl AsRef<Path>) -> io::Result<Vec<u8>> {
            let file = self.open_file(relative.as_ref(), libc::O_RDONLY, 0)?;
            if !file.metadata()?.is_file() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
            }
            let mut bytes = Vec::new();
            let mut file = file;
            file.read_to_end(&mut bytes)?;
            Ok(bytes)
        }

        /// Create or truncate a regular file beneath this root.
        ///
        /// Existing symlinks are rejected atomically by O_NOFOLLOW. The
        /// containing directory is opened and pinned before the final name
        /// is opened, preventing parent-component replacement from escaping
        /// the capability. As with ordinary directory capabilities, callers
        /// must not treat a writable root containing attacker-controlled
        /// hard links as an inode-isolation boundary.
        pub fn write(&self, relative: impl AsRef<Path>, bytes: &[u8]) -> io::Result<()> {
            let file = self.open_file(
                relative.as_ref(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC,
                0o600,
            )?;
            if !file.metadata()?.is_file() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
            }
            let mut file = file;
            file.write_all(bytes)?;
            file.sync_all()
        }

        /// Create missing directories beneath this root, rejecting symlinks.
        pub fn create_dir_all(&self, relative: impl AsRef<Path>) -> io::Result<()> {
            let components = checked_components(relative.as_ref())?;
            let mut current = self.root.try_clone()?;
            for component in components {
                let name = c_name(component)?;
                let mut fd = unsafe {
                    libc::openat(current.as_raw_fd(), name.as_ptr(), DIR_FLAGS)
                };
                if fd < 0 && io::Error::last_os_error().kind() == io::ErrorKind::NotFound {
                    let made = unsafe {
                        libc::mkdirat(current.as_raw_fd(), name.as_ptr(), 0o700)
                    };
                    if made < 0 {
                        let error = io::Error::last_os_error();
                        // Another creator may have won the race; still open
                        // with O_NOFOLLOW and require an actual directory.
                        if error.kind() != io::ErrorKind::AlreadyExists {
                            return Err(error);
                        }
                    }
                    fd = unsafe {
                        libc::openat(current.as_raw_fd(), name.as_ptr(), DIR_FLAGS)
                    };
                }
                if fd < 0 {
                    return Err(io::Error::last_os_error());
                }
                current = unsafe { File::from_raw_fd(fd) };
            }
            Ok(())
        }

        /// Unlink one file or symlink entry. Directories and recursive
        /// deletion are intentionally unsupported in this first capability.
        pub fn remove_file(&self, relative: impl AsRef<Path>) -> io::Result<()> {
            let (parent, name) = self.parent_and_name(relative.as_ref())?;
            let name = c_name(name)?;
            let result = unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), 0) };
            if result < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
        }

        /// Metadata for a regular file, obtained from the opened descriptor.
        pub fn metadata(&self, relative: impl AsRef<Path>) -> io::Result<std::fs::Metadata> {
            let file = self.open_file(relative.as_ref(), libc::O_RDONLY, 0)?;
            let metadata = file.metadata()?;
            if !metadata.is_file() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
            }
            Ok(metadata)
        }

        fn open_file(&self, path: &Path, access: i32, mode: u32) -> io::Result<File> {
            let (parent, name) = self.parent_and_name(path)?;
            let name = c_name(name)?;
            let fd = unsafe {
                libc::openat(
                    parent.as_raw_fd(),
                    name.as_ptr(),
                    access | FILE_FLAGS,
                    mode as libc::mode_t,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(unsafe { File::from_raw_fd(fd) })
        }

        fn parent_and_name<'a>(&self, path: &'a Path) -> io::Result<(File, &'a std::ffi::OsStr)> {
            let mut components = checked_components(path)?;
            let name = components.pop().ok_or_else(invalid_path)?;
            let mut current = self.root.try_clone()?;
            for component in components {
                let name = c_name(component)?;
                let fd = unsafe {
                    libc::openat(current.as_raw_fd(), name.as_ptr(), DIR_FLAGS)
                };
                if fd < 0 {
                    return Err(io::Error::last_os_error());
                }
                current = unsafe { File::from_raw_fd(fd) };
            }
            Ok((current, name))
        }
    }

    fn checked_components(path: &Path) -> io::Result<Vec<&std::ffi::OsStr>> {
        use std::os::unix::ffi::OsStrExt;
        use std::ffi::OsStr;
        let raw = path.as_os_str().as_bytes();
        if raw.is_empty()
            || raw[0] == b'/'
            || raw[raw.len() - 1] == b'/'
            || raw.contains(&0)
            || raw.contains(&b'\\')
        {
            return Err(invalid_path());
        }
        let mut result = Vec::new();
        for part in raw.split(|byte| *byte == b'/') {
            if part.is_empty() || part == b"." || part == b".." {
                return Err(invalid_path());
            }
            result.push(OsStr::from_bytes(part));
        }
        Ok(result)
    }

    fn c_name(name: &std::ffi::OsStr) -> io::Result<CString> {
        CString::new(name.as_bytes()).map_err(|_| invalid_path())
    }

    fn invalid_path() -> io::Error {
        io::Error::new(io::ErrorKind::InvalidInput, "path must be a non-empty relative path without dot components or NUL")
    }

    pub use RootDir as PublicRootDir;

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::fs::symlink;
        use std::sync::atomic::{AtomicU64, Ordering};

        static NEXT: AtomicU64 = AtomicU64::new(0);

        struct Temp(PathBuf);
        impl Temp {
            fn new() -> Self {
                let path = std::env::temp_dir().join(format!(
                    "alloy-root-cap-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                fs::create_dir(&path).unwrap();
                Self(path)
            }
        }
        impl Drop for Temp {
            fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
        }

        #[test]
        fn reads_and_writes_only_relative_regular_files() {
            let temp = Temp::new();
            let root = RootDir::open(&temp.0).unwrap();
            root.create_dir_all("nested/child").unwrap();
            root.write("nested/child/data.bin", b"inside").unwrap();
            assert_eq!(root.read("nested/child/data.bin").unwrap(), b"inside");
            assert_eq!(root.metadata("nested/child/data.bin").unwrap().len(), 6);
            root.remove_file("nested/child/data.bin").unwrap();
            assert_eq!(root.read("nested/child/data.bin").unwrap_err().kind(), io::ErrorKind::NotFound);
        }

        #[test]
        fn rejects_absolute_parent_and_dot_paths() {
            let temp = Temp::new();
            let root = RootDir::open(&temp.0).unwrap();
            for path in ["/etc/passwd", "../outside", "a/../outside", "./file", ""] {
                assert_eq!(root.read(path).unwrap_err().kind(), io::ErrorKind::InvalidInput, "{path}");
            }
        }

        #[test]
        fn rejects_symlinked_intermediate_directory() {
            let temp = Temp::new();
            let outside = temp.0.with_extension("outside");
            fs::create_dir(&outside).unwrap();
            fs::write(outside.join("secret"), b"outside").unwrap();
            symlink(&outside, temp.0.join("escape")).unwrap();
            let root = RootDir::open(&temp.0).unwrap();
            assert!(root.read("escape/secret").is_err());
            let _ = fs::remove_dir_all(outside);
        }

        #[test]
        fn rejects_final_symlink_for_reads_and_writes() {
            let temp = Temp::new();
            let outside = temp.0.with_extension("outside-file");
            fs::write(&outside, b"secret").unwrap();
            symlink(&outside, temp.0.join("link")).unwrap();
            let root = RootDir::open(&temp.0).unwrap();
            assert!(root.read("link").is_err());
            assert!(root.write("link", b"overwritten").is_err());
            assert_eq!(fs::read(&outside).unwrap(), b"secret");
            let _ = fs::remove_file(outside);
        }

        #[test]
        fn capability_remains_bound_to_open_root_after_rename() {
            let temp = Temp::new();
            let root = RootDir::open(&temp.0).unwrap();
            let moved = temp.0.with_extension("moved");
            fs::rename(&temp.0, &moved).unwrap();
            fs::create_dir(&temp.0).unwrap();
            root.write("still-here", b"bound").unwrap();
            assert_eq!(fs::read(moved.join("still-here")).unwrap(), b"bound");
            assert!(!temp.0.join("still-here").exists());
            let _ = fs::remove_dir_all(&moved);
        }
    }
}

#[cfg(unix)]
pub use imp::PublicRootDir as RootDir;

#[cfg(not(unix))]
#[derive(Clone, Debug)]
pub struct RootDir;

#[cfg(not(unix))]
impl RootDir {
    pub fn open(_: impl AsRef<Path>) -> io::Result<Self> {
        Err(unsupported())
    }

    pub fn read(&self, _: impl AsRef<Path>) -> io::Result<Vec<u8>> {
        Err(unsupported())
    }

    pub fn write(&self, _: impl AsRef<Path>, _: &[u8]) -> io::Result<()> {
        Err(unsupported())
    }

    pub fn create_dir_all(&self, _: impl AsRef<Path>) -> io::Result<()> {
        Err(unsupported())
    }

    pub fn remove_file(&self, _: impl AsRef<Path>) -> io::Result<()> {
        Err(unsupported())
    }
}

#[cfg(not(unix))]
fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "rooted filesystem capability is not implemented on this platform",
    )
}


/// JavaScript-facing rooted filesystem capability. Unlike the legacy
/// `File`, every operation is relative to the configured directory handle.
#[napi(namespace = "net")]
pub struct FileRoot {
    inner: RootDir,
}

#[napi(namespace = "net")]
impl FileRoot {
    #[napi(constructor)]
    pub fn new(root_path: String) -> napi::Result<Self> {
        RootDir::open(root_path)
            .map(|inner| Self { inner })
            .map_err(|error| napi::Error::from_reason(format!("cannot open filesystem root: {error}")))
    }

    /// Read a regular file beneath the root. Symlink traversal is rejected.
    #[napi]
    pub async fn read(&self, relative_path: String) -> napi::Result<Buffer> {
        let root = self.inner.clone();
        tokio::task::spawn_blocking(move || root.read(relative_path))
            .await
            .map_err(|error| napi::Error::from_reason(format!("filesystem task failed: {error}")))?
            .map(Buffer::from)
            .map_err(|error| napi::Error::from_reason(format!("rooted read failed: {error}")))
    }

    /// Create or truncate a regular file beneath the root.
    #[napi]
    pub async fn write(&self, relative_path: String, data: Either<String, Buffer>) -> napi::Result<u32> {
        let bytes = match data {
            Either::A(value) => value.into_bytes(),
            Either::B(value) => value.to_vec(),
        };
        let length = u32::try_from(bytes.len())
            .map_err(|_| napi::Error::from_reason("write exceeds the supported return length"))?;
        let root = self.inner.clone();
        tokio::task::spawn_blocking(move || root.write(relative_path, &bytes))
            .await
            .map_err(|error| napi::Error::from_reason(format!("filesystem task failed: {error}")))?
            .map_err(|error| napi::Error::from_reason(format!("rooted write failed: {error}")))?;
        Ok(length)
    }

    /// Create missing directories beneath the root without following links.
    #[napi(js_name = "createDirAll")]
    pub async fn create_dir_all(&self, relative_path: String) -> napi::Result<()> {
        let root = self.inner.clone();
        tokio::task::spawn_blocking(move || root.create_dir_all(relative_path))
            .await
            .map_err(|error| napi::Error::from_reason(format!("filesystem task failed: {error}")))?
            .map_err(|error| napi::Error::from_reason(format!("rooted mkdir failed: {error}")))
    }

    /// Remove one file entry. Directories and recursive deletion are not
    /// supported by this capability API.
    #[napi(js_name = "removeFile")]
    pub async fn remove_file(&self, relative_path: String) -> napi::Result<()> {
        let root = self.inner.clone();
        tokio::task::spawn_blocking(move || root.remove_file(relative_path))
            .await
            .map_err(|error| napi::Error::from_reason(format!("filesystem task failed: {error}")))?
            .map_err(|error| napi::Error::from_reason(format!("rooted remove failed: {error}")))
    }
}
