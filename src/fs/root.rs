//! Descriptor-relative rooted filesystem capability.
//!
//! The root directory is the authority boundary. Relative paths are walked
//! one component at a time with O_NOFOLLOW and directory file descriptors;
//! operations never canonicalize an untrusted child path and then reopen it.
//!
//! Unix uses descriptor-relative openat operations; Windows uses cap-std's
//! handle-relative directory implementation. Other targets fail closed.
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
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::path::PathBuf;

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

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
            let mut file = self.open_read(relative)?;
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            Ok(bytes)
        }

        /// Open a regular file beneath this root without following symlinks.
        pub fn open_read(&self, relative: impl AsRef<Path>) -> io::Result<File> {
            let file = self.open_file(relative.as_ref(), libc::O_RDONLY, 0)?;
            if !file.metadata()?.is_file() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
            }
            Ok(file)
        }

        /// Return false only when the file is absent.
        pub fn exists(&self, relative: impl AsRef<Path>) -> io::Result<bool> {
            match self.open_read(relative) {
                Ok(_) => Ok(true),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
                Err(error) => Err(error),
            }
        }

        /// Size of a regular file, read from the opened descriptor.
        pub fn size(&self, relative: impl AsRef<Path>) -> io::Result<u64> {
            Ok(self.open_read(relative)?.metadata()?.len())
        }

        /// Atomically replace a leaf with a fresh regular file. A destination
        /// symlink is replaced as a directory entry, never opened or followed.
        pub fn write(&self, relative: impl AsRef<Path>, bytes: &[u8]) -> io::Result<()> {
            let (parent, destination) = self.parent_and_name(relative.as_ref())?;
            let destination = c_name(destination)?;
            let mut temp_name = None;
            let mut temp_file = None;
            for _ in 0..32 {
                let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
                let candidate = CString::new(format!(".alloy-net-tmp-{}-{id}", std::process::id()))
                    .map_err(|_| invalid_path())?;
                let fd = unsafe {
                    libc::openat(parent.as_raw_fd(), candidate.as_ptr(),
                        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL
                            | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                        0o600 as libc::mode_t)
                };
                if fd >= 0 {
                    temp_name = Some(candidate);
                    temp_file = Some(unsafe { File::from_raw_fd(fd) });
                    break;
                }
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::AlreadyExists { return Err(error); }
            }
            let temp_name = temp_name.ok_or_else(|| io::Error::new(
                io::ErrorKind::AlreadyExists, "could not allocate a temporary file"
            ))?;
            let mut temp_file = temp_file.expect("temporary name and file are paired");
            let write_result = temp_file.write_all(bytes).and_then(|_| temp_file.sync_all());
            drop(temp_file);
            if let Err(error) = write_result {
                unsafe { libc::unlinkat(parent.as_raw_fd(), temp_name.as_ptr(), 0) };
                return Err(error);
            }
            let result = unsafe {
                libc::renameat(parent.as_raw_fd(), temp_name.as_ptr(),
                    parent.as_raw_fd(), destination.as_ptr())
            };
            if result < 0 {
                let error = io::Error::last_os_error();
                unsafe { libc::unlinkat(parent.as_raw_fd(), temp_name.as_ptr(), 0) };
                return Err(error);
            }
            Ok(())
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
            let file = self.open_read(relative)?;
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
            use std::os::windows::fs::symlink_file;
            if symlink_file(outside.join("secret"), temp.0.join("escape-file")).is_ok() {
                assert!(root.read("escape-file").is_err());
                root.write("escape-file", b"safe").unwrap();
                assert_eq!(fs::read(outside.join("secret")).unwrap(), b"outside");
            }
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
        fn atomic_write_replaces_symlink_entry_without_touching_target() {
            let temp = Temp::new();
            let outside = temp.0.with_extension("outside-atomic");
            fs::write(&outside, b"secret").unwrap();
            symlink(&outside, temp.0.join("replace-link")).unwrap();
            let root = RootDir::open(&temp.0).unwrap();
            root.write("replace-link", b"safe").unwrap();
            assert_eq!(fs::read(&outside).unwrap(), b"secret");
            assert_eq!(fs::read(temp.0.join("replace-link")).unwrap(), b"safe");
            let _ = fs::remove_file(outside);
        }

        #[test]
        fn delete_unlinks_symlink_entry_without_touching_target() {
            let temp = Temp::new();
            let outside = temp.0.with_extension("outside-delete");
            fs::write(&outside, b"secret").unwrap();
            symlink(&outside, temp.0.join("delete-link")).unwrap();
            let root = RootDir::open(&temp.0).unwrap();
            root.remove_file("delete-link").unwrap();
            assert_eq!(fs::read(&outside).unwrap(), b"secret");
            assert!(!temp.0.join("delete-link").exists());
            let _ = fs::remove_file(outside);
        }

        #[test]
        fn concurrent_leaf_symlink_swaps_never_read_outside_target() {
            let temp = Temp::new();
            let outside = temp.0.with_extension("outside-race");
            fs::write(&outside, b"secret").unwrap();
            fs::write(temp.0.join("victim"), b"safe").unwrap();
            let root = RootDir::open(&temp.0).unwrap();
            let root_path = temp.0.clone();
            let outside_path = outside.clone();
            let mutator = std::thread::spawn(move || {
                for _ in 0..250 {
                    let victim = root_path.join("victim");
                    let _ = fs::remove_file(&victim);
                    symlink(&outside_path, &victim).unwrap();
                    fs::remove_file(&victim).unwrap();
                    fs::write(&victim, b"safe").unwrap();
                }
            });
            for _ in 0..500 {
                match root.read("victim") {
                    Ok(bytes) => assert_eq!(bytes, b"safe"),
                    Err(error) if error.kind() == io::ErrorKind::NotFound
                        || error.kind() == io::ErrorKind::PermissionDenied
                        || error.raw_os_error() == Some(libc::ELOOP) => {}
                    Err(error) => panic!("unexpected read error during symlink swap: {error}"),
                }
            }
            mutator.join().unwrap();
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

#[cfg(windows)]
mod windows_impl {
    use super::*;
    use cap_std::ambient_authority;
    use cap_std::fs::{Dir, OpenOptions};
    use std::io::{Read, Write};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    /// Windows directory capability backed by cap-std's open directory handle.
    /// All descendant operations are resolved relative to this handle using
    /// Windows handle-relative filesystem operations; cap-std rejects paths
    /// and reparse-point resolutions that would escape the directory.
    #[derive(Clone)]
    pub struct RootDir {
        root: Arc<Dir>,
        display_path: Arc<PathBuf>,
    }

    impl RootDir {
        pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
            let canonical = std::fs::canonicalize(path)?;
            let root = Dir::open_ambient_dir(&canonical, ambient_authority())?;
            if !root.dir_metadata()?.is_dir() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "root is not a directory"));
            }
            // canonicalize may return the Win32 extended-length prefix. Strip
            // it from the informational JS path so Node's fileURLToPath/path
            // module compare like-for-like drive and UNC paths.
            let canonical_text = canonical.to_string_lossy();
            let display = if let Some(unc) = canonical_text.strip_prefix(r"\\?\UNC\") {
                PathBuf::from(format!(r"\\{unc}"))
            } else if let Some(local) = canonical_text.strip_prefix(r"\\?\") {
                PathBuf::from(local)
            } else {
                canonical.clone()
            };
            Ok(Self { root: Arc::new(root), display_path: Arc::new(display) })
        }

        pub fn root_path(&self) -> &Path {
            self.display_path.as_path()
        }

        pub fn read(&self, relative: impl AsRef<Path>) -> io::Result<Vec<u8>> {
            let mut file = self.open_read(relative)?;
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            Ok(bytes)
        }

        pub fn open_read(&self, relative: impl AsRef<Path>) -> io::Result<std::fs::File> {
            let path = checked_windows_path(relative.as_ref())?;
            let file = self.root.open(path)?.into_std();
            if !file.metadata()?.is_file() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
            }
            Ok(file)
        }

        pub fn exists(&self, relative: impl AsRef<Path>) -> io::Result<bool> {
            let path = checked_windows_path(relative.as_ref())?;
            if !self.root.try_exists(path)? { return Ok(false); }
            match self.open_read(path) {
                Ok(_) => Ok(true),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
                Err(error) => Err(error),
            }
        }

        pub fn size(&self, relative: impl AsRef<Path>) -> io::Result<u64> {
            Ok(self.open_read(relative)?.metadata()?.len())
        }

        /// Atomically replace a leaf using a temporary file and a rename
        /// relative to the already-open directory capability.
        pub fn write(&self, relative: impl AsRef<Path>, bytes: &[u8]) -> io::Result<()> {
            let path = checked_windows_path(relative.as_ref())?;
            let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
            let leaf = path.file_name().ok_or_else(invalid_windows_path)?;
            let mut last_error = None;
            for _ in 0..32 {
                let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
                let temp = parent.join(format!(".alloy-net-tmp-{}-{id}", std::process::id()));
                let mut options = OpenOptions::new();
                options.write(true).create_new(true);
                match self.root.open_with(&temp, &options) {
                    Ok(mut file) => {
                        let result = file.write_all(bytes).and_then(|_| file.sync_all());
                        drop(file);
                        if let Err(error) = result {
                            let _ = self.root.remove_file(&temp);
                            return Err(error);
                        }
                        let destination = parent.join(leaf);
                        if let Err(error) = self.root.rename(&temp, &self.root, &destination) {
                            let _ = self.root.remove_file(&temp);
                            return Err(error);
                        }
                        return Ok(());
                    }
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => last_error = Some(error),
                    Err(error) => return Err(error),
                }
            }
            Err(last_error.unwrap_or_else(|| io::Error::new(
                io::ErrorKind::AlreadyExists, "could not allocate a temporary file"
            )))
        }

        pub fn create_dir_all(&self, relative: impl AsRef<Path>) -> io::Result<()> {
            let path = checked_windows_path(relative.as_ref())?;
            self.root.create_dir_all(path)
        }

        pub fn remove_file(&self, relative: impl AsRef<Path>) -> io::Result<()> {
            let path = checked_windows_path(relative.as_ref())?;
            self.root.remove_file(path)
        }

        pub fn metadata(&self, relative: impl AsRef<Path>) -> io::Result<std::fs::Metadata> {
            self.open_read(relative)?.metadata()
        }
    }

    fn checked_windows_path(path: &Path) -> io::Result<&Path> {
        let raw = path.to_str().ok_or_else(invalid_windows_path)?;
        if raw.is_empty() || raw.starts_with('/') || raw.ends_with('/')
            || raw.contains('\\') || raw.contains(':') || raw.contains('\0')
            || raw.chars().any(|c| c.is_control())
        {
            return Err(invalid_windows_path());
        }
        for part in raw.split('/') {
            let trimmed = part.trim_end_matches(|c| c == '.' || c == ' ');
            let stem = trimmed.split('.').next().unwrap_or("").to_ascii_uppercase();
            if part.is_empty() || part == "." || part == ".." || trimmed != part
                || matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "COM1" | "COM2" | "COM3" | "COM4" | "COM5" | "COM6" | "COM7" | "COM8" | "COM9" | "LPT1" | "LPT2" | "LPT3" | "LPT4" | "LPT5" | "LPT6" | "LPT7" | "LPT8" | "LPT9")
            {
                return Err(invalid_windows_path());
            }
        }
        Ok(path)
    }

    fn invalid_windows_path() -> io::Error {
        io::Error::new(io::ErrorKind::InvalidInput,
            "path must be a non-empty relative Windows path without traversal, prefixes, ADS, or reserved names")
    }

    pub use RootDir as PublicRootDir;

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::fs;
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);

        struct Temp(PathBuf);
        impl Temp {
            fn new() -> Self {
                let path = std::env::temp_dir().join(format!(
                    "alloy-root-win-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                fs::create_dir(&path).unwrap();
                Self(path)
            }
        }
        impl Drop for Temp { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } }

        #[test]
        fn rejects_windows_prefix_ads_and_ambiguous_names() {
            let temp = Temp::new();
            let root = RootDir::open(&temp.0).unwrap();
            for path in ["../outside", "/absolute", "C:/outside", "dir\\file", "file:stream", "NUL", "trailing."] {
                assert_eq!(root.read(path).unwrap_err().kind(), io::ErrorKind::InvalidInput, "{path}");
            }
        }

        #[test]
        fn atomic_write_and_remove_use_the_root_capability() {
            let temp = Temp::new();
            let root = RootDir::open(&temp.0).unwrap();
            root.create_dir_all("nested/child").unwrap();
            root.write("nested/child/data.bin", b"inside").unwrap();
            assert_eq!(root.read("nested/child/data.bin").unwrap(), b"inside");
            assert_eq!(root.size("nested/child/data.bin").unwrap(), 6);
            root.remove_file("nested/child/data.bin").unwrap();
            assert!(!root.exists("nested/child/data.bin").unwrap());
        }

        #[test]
        fn directory_reparse_point_cannot_escape_root() {
            use std::os::windows::fs::symlink_dir;
            let temp = Temp::new();
            let outside = temp.0.with_extension("outside");
            fs::create_dir(&outside).unwrap();
            fs::write(outside.join("secret"), b"outside").unwrap();
            if symlink_dir(&outside, temp.0.join("escape")).is_err() {
                let _ = fs::remove_dir_all(outside);
                return; // Windows CI may not grant symbolic-link privilege.
            }
            let root = RootDir::open(&temp.0).unwrap();
            assert!(root.read("escape/secret").is_err());
            let _ = fs::remove_dir_all(outside);
        }

        #[test]
        fn root_handle_remains_bound_after_root_rename() {
            let temp = Temp::new();
            let root = RootDir::open(&temp.0).unwrap();
            let moved = temp.0.with_extension("moved");
            if fs::rename(&temp.0, &moved).is_ok() {
                fs::create_dir(&temp.0).unwrap();
                root.write("still-here", b"bound").unwrap();
                assert_eq!(fs::read(moved.join("still-here")).unwrap(), b"bound");
                assert!(!temp.0.join("still-here").exists());
                let _ = fs::remove_dir_all(&moved);
            } else {
                // Some Windows handle sharing modes pin the root name itself.
                root.write("still-here", b"bound").unwrap();
                assert_eq!(fs::read(temp.0.join("still-here")).unwrap(), b"bound");
            }
        }
    }
}

#[cfg(windows)]
pub use windows_impl::PublicRootDir as RootDir;

#[cfg(all(not(unix), not(windows)))]
#[derive(Clone, Debug)]
pub struct RootDir;

#[cfg(all(not(unix), not(windows)))]
impl RootDir {
    pub fn open(_: impl AsRef<Path>) -> io::Result<Self> {
        Err(unsupported())
    }

    pub fn root_path(&self) -> &Path { Path::new("") }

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

    pub fn open_read(&self, _: impl AsRef<Path>) -> io::Result<std::fs::File> {
        Err(unsupported())
    }

    pub fn exists(&self, _: impl AsRef<Path>) -> io::Result<bool> {
        Err(unsupported())
    }

    pub fn size(&self, _: impl AsRef<Path>) -> io::Result<u64> {
        Err(unsupported())
    }
}

#[cfg(all(not(unix), not(windows)))]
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

    /// Canonical path selected when this capability was opened.
    #[napi(getter, js_name = "rootPath")]
    pub fn root_path(&self) -> String {
        self.inner.root_path().to_string_lossy().into_owned()
    }

    /// Open a stable file handle for lazy metadata and range reads.
    #[napi(js_name = "openSource")]
    pub async fn open_source(&self, relative_path: String) -> napi::Result<FileRootSource> {
        let root = self.inner.clone();
        let file = tokio::task::spawn_blocking(move || root.open_read(relative_path))
            .await
            .map_err(|error| napi::Error::from_reason(format!("filesystem task failed: {error}")))?
            .map_err(|error| napi::Error::from_reason(format!("rooted source open failed: {error}")))?;
        let metadata = file.metadata()
            .map_err(|error| napi::Error::from_reason(format!("rooted source metadata failed: {error}")))?;
        if metadata.len() > 9_007_199_254_740_991 {
            return Err(napi::Error::from_reason("rooted source exceeds JavaScript's safe integer range"));
        }
        let last_modified = metadata.modified().ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs_f64() * 1000.0);
        Ok(FileRootSource {
            file: std::sync::Arc::new(std::sync::Mutex::new(Some(file))),
            size: metadata.len(),
            last_modified,
            modified_time: metadata.modified().ok(),
        })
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

    /// Atomically replace a regular file beneath the root.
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

    /// Return false only when a regular file is missing.
    #[napi]
    pub async fn exists(&self, relative_path: String) -> napi::Result<bool> {
        let root = self.inner.clone();
        tokio::task::spawn_blocking(move || root.exists(relative_path))
            .await
            .map_err(|error| napi::Error::from_reason(format!("filesystem task failed: {error}")))?
            .map_err(|error| napi::Error::from_reason(format!("rooted exists failed: {error}")))
    }

    /// Return the size of a regular file.
    #[napi]
    pub async fn size(&self, relative_path: String) -> napi::Result<f64> {
        let root = self.inner.clone();
        let size = tokio::task::spawn_blocking(move || root.size(relative_path))
            .await
            .map_err(|error| napi::Error::from_reason(format!("filesystem task failed: {error}")))?
            .map_err(|error| napi::Error::from_reason(format!("rooted size failed: {error}")))?;
        Ok(size as f64)
    }

    /// Stream a regular file in bounded 64 KiB chunks.
    #[napi]
    pub fn stream<'env>(&self, relative_path: String, env: &'env Env) -> napi::Result<ReadableStream<'env, Buffer>> {
        use futures::StreamExt;
        use tokio::io::AsyncReadExt;
        let root = self.inner.clone();
        let stream = futures::stream::try_unfold(
            (None::<tokio::fs::File>, root, relative_path),
            |(file, root, path)| async move {
                let mut file = match file {
                    Some(file) => file,
                    None => {
                        let root_for_open = root.clone();
                        let path_for_open = path.clone();
                        let opened = tokio::task::spawn_blocking(move || root_for_open.open_read(path_for_open))
                            .await
                            .map_err(|error| napi::Error::from_reason(format!("filesystem task failed: {error}")))?
                            .map_err(|error| napi::Error::from_reason(format!("rooted stream open failed: {error}")))?;
                        tokio::fs::File::from_std(opened)
                    }
                };
                let mut bytes = vec![0; 65536];
                let count = file.read(&mut bytes).await
                    .map_err(|error| napi::Error::from_reason(format!("rooted stream read failed: {error}")))?;
                if count == 0 { return Ok(None); }
                bytes.truncate(count);
                Ok(Some((Buffer::from(bytes), (Some(file), root, path))))
            },
        ).boxed();
        ReadableStream::new(env, stream)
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

/// Metadata for a file handle opened through FileRoot.
#[napi(object, namespace = "net")]
pub struct FileRootSourceStat {
    pub size: f64,
    pub last_modified: Option<f64>,
}

/// A stable, already-opened regular-file source. The handle pins the opened
/// file identity across later path replacement; range reads never reopen the
/// mutable pathname.
#[napi(namespace = "net")]
pub struct FileRootSource {
    file: std::sync::Arc<std::sync::Mutex<Option<std::fs::File>>>,
    size: u64,
    last_modified: Option<f64>,
    modified_time: Option<std::time::SystemTime>,
}

#[napi(namespace = "net")]
impl FileRootSource {
    #[napi]
    pub fn stat(&self) -> FileRootSourceStat {
        FileRootSourceStat {
            size: self.size as f64,
            last_modified: self.last_modified,
        }
    }

    /// Read a half-open byte range as a backpressured stream of <=64 KiB chunks.
    #[napi]
    pub fn stream<'env>(&self, start: f64, end: f64, env: &'env Env) -> napi::Result<ReadableStream<'env, Buffer>> {
        use futures::StreamExt;
        if !start.is_finite() || !end.is_finite() || start.fract() != 0.0 || end.fract() != 0.0
            || start < 0.0 || end < start || end > self.size as f64
            || start > 9_007_199_254_740_991.0 || end > 9_007_199_254_740_991.0
        {
            return Err(napi::Error::from_reason("invalid rooted source byte range"));
        }
        let file = self.file.clone();
        let expected_size = self.size;
        let expected_modified = self.modified_time;
        let stream = futures::stream::try_unfold(
            (file, start as u64, end as u64),
            move |(file, position, end)| async move {
                if position >= end { return Ok(None); }
                let remaining = (end - position).min(65536) as usize;
                let file_for_read = file.clone();
                let (bytes, count) = tokio::task::spawn_blocking(move || {
                    use std::io::{Read, Seek, SeekFrom};
                    let mut guard = file_for_read.lock().map_err(|_| std::io::Error::other("rooted source lock poisoned"))?;
                    let handle = guard.as_mut().ok_or_else(|| std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe, "rooted source is closed"
                    ))?;
                    let current = handle.metadata()?;
                    if current.len() != expected_size
                        || expected_modified.is_some_and(|expected| current.modified().ok() != Some(expected))
                    {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData, "rooted source changed after it was opened"
                        ));
                    }
                    handle.seek(SeekFrom::Start(position))?;
                    let mut bytes = vec![0; remaining];
                    let count = handle.read(&mut bytes)?;
                    bytes.truncate(count);
                    Ok::<_, std::io::Error>((bytes, count))
                }).await.map_err(|error| napi::Error::from_reason(format!("filesystem task failed: {error}")))?
                  .map_err(|error| napi::Error::from_reason(format!("rooted source range read failed: {error}")))?;
                if count == 0 {
                    return Err(napi::Error::from_reason("rooted source ended before the requested range"));
                }
                Ok(Some((Buffer::from(bytes), (file, position + count as u64, end))))
            },
        ).boxed();
        ReadableStream::new(env, stream)
    }

    /// Close the source. Existing streams stop on their next pull.
    #[napi]
    pub fn close(&self) -> napi::Result<()> {
        let mut guard = self.file.lock()
            .map_err(|_| napi::Error::from_reason("rooted source lock poisoned"))?;
        guard.take();
        Ok(())
    }
}
