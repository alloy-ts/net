//! Windows handle-relative rooted filesystem backend.
//!
//! Child names are opened relative to retained directory HANDLEs through
//! NtCreateFile. OBJ_DONT_REPARSE and FILE_OPEN_REPARSE_POINT prevent reparse
//! traversal. No child path is concatenated with the root path and reopened.
use napi::bindgen_prelude::*;
use napi_derive::napi;
use std::ffi::{c_void, OsStr};
use std::fs::{File as StdFile, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

type Handle = *mut c_void;
type NtStatus = i32;

const FILE_LIST_DIRECTORY: u32 = 0x0001;
const FILE_READ_DATA: u32 = 0x0001;
const FILE_WRITE_DATA: u32 = 0x0002;
const FILE_READ_ATTRIBUTES: u32 = 0x0080;
const FILE_ADD_FILE: u32 = 0x0002;
const FILE_TRAVERSE: u32 = 0x0020;
const FILE_DELETE_CHILD: u32 = 0x0040;
const DELETE: u32 = 0x0001_0000;
const SYNCHRONIZE: u32 = 0x0010_0000;
const SHARE_ALL: u32 = 0x0000_0007;
const OBJ_CASE_INSENSITIVE: u32 = 0x0000_0040;
const OBJ_DONT_REPARSE: u32 = 0x0000_1000;
const FILE_OPEN: u32 = 1;
const FILE_CREATE: u32 = 2;
const FILE_DIRECTORY_FILE: u32 = 0x0000_0001;
const FILE_NON_DIRECTORY_FILE: u32 = 0x0000_0040;
const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x0000_0020;
const FILE_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const FILE_RENAME_INFORMATION_CLASS: u32 = 10;
const FILE_DISPOSITION_INFORMATION_CLASS: u32 = 13;

#[repr(C)]
struct UnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: *mut u16,
}
#[repr(C)]
struct ObjectAttributes {
    length: u32,
    root_directory: Handle,
    object_name: *mut UnicodeString,
    attributes: u32,
    security_descriptor: *mut c_void,
    security_quality_of_service: *mut c_void,
}
#[repr(C)]
struct IoStatusBlock {
    status: isize,
    information: usize,
}
#[repr(C)]
struct FileRenameInformation {
    replace_if_exists: u8,
    root_directory: Handle,
    file_name_length: u32,
    file_name: [u16; 1],
}
#[repr(C)]
struct FileDispositionInformation {
    delete_file: u8,
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtCreateFile(
        file_handle: *mut Handle,
        desired_access: u32,
        object_attributes: *mut ObjectAttributes,
        io_status_block: *mut IoStatusBlock,
        allocation_size: *mut i64,
        file_attributes: u32,
        share_access: u32,
        create_disposition: u32,
        create_options: u32,
        ea_buffer: *mut c_void,
        ea_length: u32,
    ) -> NtStatus;
    fn NtSetInformationFile(
        file_handle: Handle,
        io_status_block: *mut IoStatusBlock,
        file_information: *mut c_void,
        length: u32,
        information_class: u32,
    ) -> NtStatus;
    fn RtlNtStatusToDosError(status: NtStatus) -> u32;
}

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

fn io_status(status: NtStatus) -> io::Error {
    // SAFETY: RtlNtStatusToDosError is a pure ntdll status conversion.
    let code = unsafe { RtlNtStatusToDosError(status) };
    io::Error::from_raw_os_error(code as i32)
}
fn invalid_path() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "path must be a non-empty relative path without dot, parent, empty, ADS, or reparse components")
}
fn components(path: &str) -> io::Result<Vec<&str>> {
    if path.is_empty() || path.starts_with('/') || path.starts_with('\\') || path.contains('\\') || path.contains('\0') {
        return Err(invalid_path());
    }
    let parts: Vec<_> = path.split('/').collect();
    if parts.iter().any(|part| {
        part.is_empty() || *part == "." || *part == ".." ||
        part.contains(':') || part.ends_with('.') || part.ends_with(' ') ||
        is_dos_device_name(part)
    }) {
        return Err(invalid_path());
    }
    Ok(parts)
}
fn is_dos_device_name(name: &str) -> bool {
    // Win32 treats device names as reserved even when an extension is
    // appended. Trim spaces/dots from the stem as well: otherwise names
    // such as "CON .txt" can alias a device after Win32 normalization.
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches([' ', '.'])
        .to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|suffix| {
            matches!(suffix, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9"
                | "¹" | "²" | "³")
        })
    })
}
fn wide_component(name: &str) -> io::Result<Vec<u16>> {
    if name.is_empty() || name.contains('\0') { return Err(invalid_path()); }
    let wide: Vec<u16> = OsStr::new(name).encode_wide().collect();
    if wide.is_empty() || wide.len() > (u16::MAX as usize / 2) { return Err(invalid_path()); }
    Ok(wide)
}
fn open_relative(parent: &StdFile, name: &str, access: u32, disposition: u32, options: u32, attrs: u32) -> io::Result<StdFile> {
    let mut name = wide_component(name)?;
    let mut unicode = UnicodeString {
        length: (name.len() * 2) as u16,
        maximum_length: (name.len() * 2) as u16,
        buffer: name.as_mut_ptr(),
    };
    let mut object = ObjectAttributes {
        length: std::mem::size_of::<ObjectAttributes>() as u32,
        root_directory: parent.as_raw_handle() as Handle,
        object_name: &mut unicode,
        attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
        security_descriptor: ptr::null_mut(),
        security_quality_of_service: ptr::null_mut(),
    };
    let mut handle: Handle = ptr::null_mut();
    let mut status_block = IoStatusBlock { status: 0, information: 0 };
    // SAFETY: all pointers refer to live stack/heap values for the duration of NtCreateFile;
    // RootDirectory is a live directory handle and ObjectName contains one validated component.
    let status = unsafe {
        NtCreateFile(
            &mut handle, access, &mut object, &mut status_block, ptr::null_mut(),
            attrs, SHARE_ALL, disposition,
            options | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            ptr::null_mut(), 0,
        )
    };
    if status < 0 { return Err(io_status(status)); }
    if handle.is_null() { return Err(io::Error::new(io::ErrorKind::Other, "NtCreateFile returned a null handle")); }
    // SAFETY: successful NtCreateFile transfers ownership of a new HANDLE.
    Ok(unsafe { StdFile::from_raw_handle(handle) })
}
fn mark_delete(file: &StdFile) -> io::Result<()> {
    let mut info = FileDispositionInformation { delete_file: 1 };
    let mut status_block = IoStatusBlock { status: 0, information: 0 };
    // SAFETY: info is the correctly-sized FILE_DISPOSITION_INFORMATION buffer.
    let status = unsafe {
        NtSetInformationFile(
            file.as_raw_handle() as Handle,
            &mut status_block,
            &mut info as *mut _ as *mut c_void,
            std::mem::size_of_val(&info) as u32,
            FILE_DISPOSITION_INFORMATION_CLASS,
        )
    };
    if status < 0 { Err(io_status(status)) } else { Ok(()) }
}
fn rename_relative(file: &StdFile, parent: &StdFile, name: &str) -> io::Result<()> {
    let wide = wide_component(name)?;
    let name_bytes = (wide.len() * 2) as u32;
    let offset = std::mem::offset_of!(FileRenameInformation, file_name);
    let total = offset + wide.len() * 2;
    let mut storage = vec![0u64; (total + 7) / 8];
    let base = storage.as_mut_ptr() as *mut u8;
    // SAFETY: storage is suitably aligned and large enough for the fixed header and UTF-16 name.
    unsafe {
        ptr::write_unaligned(base.add(std::mem::offset_of!(FileRenameInformation, replace_if_exists)), 1u8);
        ptr::write_unaligned(base.add(std::mem::offset_of!(FileRenameInformation, root_directory)) as *mut Handle, parent.as_raw_handle() as Handle);
        ptr::write_unaligned(base.add(std::mem::offset_of!(FileRenameInformation, file_name_length)) as *mut u32, name_bytes);
        ptr::copy_nonoverlapping(wide.as_ptr(), base.add(offset) as *mut u16, wide.len());
    }
    let mut status_block = IoStatusBlock { status: 0, information: 0 };
    // SAFETY: buffer is a valid FILE_RENAME_INFORMATION with RootDirectory set to the pinned parent handle.
    let status = unsafe {
        NtSetInformationFile(
            file.as_raw_handle() as Handle,
            &mut status_block,
            base as *mut c_void,
            total as u32,
            FILE_RENAME_INFORMATION_CLASS,
        )
    };
    if status < 0 { Err(io_status(status)) } else { Ok(()) }
}

#[derive(Clone)]
struct Root {
    directory: Arc<StdFile>,
    writable_directory: Option<Arc<StdFile>>,
}
impl Root {
    fn open(path: &str) -> io::Result<Self> {
        if !Path::new(path).is_absolute() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "filesystem root must be an absolute path"));
        }
        let read_access =
            FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE;
        let write_access = read_access | FILE_ADD_FILE | FILE_DELETE_CHILD;
        let open_directory = |access| {
            OpenOptions::new()
                .access_mode(access)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(path)
        };
        // A read-only root remains a valid read capability. Retain the
        // stronger handle only when the caller's ACL permits child writes.
        let (directory, writable_directory) = match open_directory(write_access) {
            Ok(directory) => {
                let directory = Arc::new(directory);
                (directory.clone(), Some(directory))
            }
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                (Arc::new(open_directory(read_access)?), None)
            }
            Err(error) => return Err(error),
        };
        let metadata = directory.metadata()?;
        use std::os::windows::fs::MetadataExt;
        if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "filesystem root must be a non-reparse directory"));
        }
        Ok(Self { directory, writable_directory })
    }
    fn parent(&self, path: &str) -> io::Result<(StdFile, String)> {
        let parts = components(path)?;
        let mut current = self.directory.try_clone()?;
        for component in &parts[..parts.len() - 1] {
            let next = open_relative(
                &current,
                component,
                FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                FILE_OPEN,
                FILE_DIRECTORY_FILE,
                0,
            )?;
            let metadata = next.metadata()?;
            use std::os::windows::fs::MetadataExt;
            if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "reparse or non-directory parent component"));
            }
            current = next;
        }
        Ok((current, parts[parts.len() - 1].to_owned()))
    }
    fn parent_for_write(&self, path: &str) -> io::Result<(StdFile, String)> {
        let parts = components(path)?;
        let mut current = if parts.len() == 1 {
            self.writable_directory
                .as_ref()
                .ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied, "root directory is not writable"))?
                .try_clone()?
        } else {
            self.directory.try_clone()?
        };
        let read_access =
            FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE;
        let write_access = read_access | FILE_ADD_FILE | FILE_DELETE_CHILD;
        for (index, component) in parts[..parts.len() - 1].iter().enumerate() {
            // Only the final parent needs create/replace rights. Earlier
            // ancestors are traversal handles and may be read-only.
            let access = if index + 1 == parts.len() - 1 {
                write_access
            } else {
                read_access
            };
            let next = open_relative(
                &current,
                component,
                access,
                FILE_OPEN,
                FILE_DIRECTORY_FILE,
                0,
            )?;
            let metadata = next.metadata()?;
            use std::os::windows::fs::MetadataExt;
            if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "reparse or non-directory parent component"));
            }
            current = next;
        }
        Ok((current, parts[parts.len() - 1].to_owned()))
    }
    fn open_read(&self, path: &str) -> io::Result<StdFile> {
        let (parent, name) = self.parent(path)?;
        let file = open_relative(
            &parent, &name, FILE_READ_DATA | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            FILE_OPEN, FILE_NON_DIRECTORY_FILE, 0,
        )?;
        let metadata = file.metadata()?;
        use std::os::windows::fs::MetadataExt;
        if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "only non-reparse regular files are accessible"));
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
    fn write_file(&self, path: &str, bytes: &[u8]) -> io::Result<()> {
        let (parent, destination) = self.parent_for_write(path)?;
        let mut temp = None;
        for _ in 0..32 {
            let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let name = format!(".alloy-net-tmp-{}-{id}", std::process::id());
            match open_relative(
                &parent, &name, FILE_WRITE_DATA | FILE_READ_ATTRIBUTES | DELETE | SYNCHRONIZE,
                FILE_CREATE, FILE_NON_DIRECTORY_FILE, 0x80,
            ) {
                Ok(file) => { temp = Some((name, file)); break; }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        let (temp_name, mut file) = temp.ok_or_else(|| io::Error::new(io::ErrorKind::AlreadyExists, "could not allocate temporary file"))?;
        let write_result = file.write_all(bytes).and_then(|_| file.sync_all());
        if let Err(error) = write_result {
            let _ = mark_delete(&file);
            return Err(error);
        }
        if let Err(error) = rename_relative(&file, &parent, &destination) {
            let _ = mark_delete(&file);
            return Err(error);
        }
        drop(file);
        let _ = temp_name;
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
    fn delete(&self, path: &str) -> io::Result<()> {
        let (parent, name) = self.parent(path)?;
        // Do not request FILE_NON_DIRECTORY_FILE here: that flag also
        // rejects directory symlinks opened with FILE_OPEN_REPARSE_POINT.
        // We must open the reparse entry itself, then distinguish it from a
        // real directory before marking the entry for deletion.
        let file = open_relative(
            &parent, &name, DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            FILE_OPEN, 0, 0,
        )?;
        let metadata = file.metadata()?;
        use std::os::windows::fs::MetadataExt;
        if metadata.is_dir()
            && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
        {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "directory deletion is not supported"));
        }
        mark_delete(&file)
    }
}

fn napi_error(error: impl std::fmt::Display) -> napi::Error {
    napi::Error::from_reason(format!("rooted filesystem operation failed: {error}"))
}

#[napi(namespace = "net")]
pub struct RootedFs { root: Root, root_path: String }

#[napi(namespace = "net")]
impl RootedFs {
    #[napi(constructor)]
    pub fn new(root_path: String) -> napi::Result<Self> {
        Root::open(&root_path).map(|root| Self { root, root_path }).map_err(napi_error)
    }
    #[napi(getter, js_name = "rootPath")]
    pub fn root_path(&self) -> String { self.root_path.clone() }
    #[napi]
    pub async fn open(&self, path: String) -> napi::Result<RootedFile> {
        let root = self.root.clone();
        let file = tokio::task::spawn_blocking(move || root.open_read(&path))
            .await.map_err(napi_error)?.map_err(napi_error)?;
        Ok(RootedFile { file: Mutex::new(Some(Arc::new(file))), closed: Arc::new(AtomicBool::new(false)) })
    }
    #[napi]
    pub async fn read(&self, path: String) -> napi::Result<Buffer> {
        let root = self.root.clone();
        let bytes = tokio::task::spawn_blocking(move || root.read_file(&path))
            .await.map_err(napi_error)?.map_err(napi_error)?;
        Ok(bytes.into())
    }
    #[napi]
    pub async fn write(&self, path: String, data: Either<String, Buffer>) -> napi::Result<u32> {
        let bytes = match data { Either::A(value) => value.into_bytes(), Either::B(value) => value.to_vec() };
        let length = u32::try_from(bytes.len()).map_err(|_| napi::Error::from_reason("write exceeds the 4 GiB API limit"))?;
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || root.write_file(&path, &bytes))
            .await.map_err(napi_error)?.map_err(napi_error)?;
        Ok(length)
    }
    #[napi]
    pub async fn exists(&self, path: String) -> napi::Result<bool> {
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || root.exists(&path)).await.map_err(napi_error)?.map_err(napi_error)
    }
    #[napi]
    pub async fn size(&self, path: String) -> napi::Result<f64> {
        let root = self.root.clone();
        let size = tokio::task::spawn_blocking(move || root.size(&path)).await.map_err(napi_error)?.map_err(napi_error)?;
        if size > 9_007_199_254_740_991 {
            return Err(napi::Error::from_reason("file size exceeds JavaScript safe integer range"));
        }
        Ok(size as f64)
    }
    #[napi]
    pub async fn delete(&self, path: String) -> napi::Result<()> {
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || root.delete(&path)).await.map_err(napi_error)?.map_err(napi_error)
    }
    #[napi]
    pub fn stream<'env>(&self, path: String, env: &'env Env) -> napi::Result<ReadableStream<'env, Buffer>> {
        use futures::StreamExt;
        use tokio::io::AsyncReadExt;
        let root = self.root.clone();
        let stream = futures::stream::try_unfold((None::<tokio::fs::File>, root, path), |(file, root, path)| async move {
            let mut file = match file {
                Some(file) => file,
                None => {
                    let p = path.clone();
                    let r = root.clone();
                    let opened = tokio::task::spawn_blocking(move || r.open_read(&p)).await.map_err(napi_error)?.map_err(napi_error)?;
                    tokio::fs::File::from_std(opened)
                }
            };
            let mut bytes = vec![0; 65536];
            let count = file.read(&mut bytes).await.map_err(napi_error)?;
            if count == 0 { return Ok(None); }
            bytes.truncate(count);
            Ok(Some((Buffer::from(bytes), (Some(file), root, path))))
        }).boxed();
        ReadableStream::new(env, stream)
    }
}


/// An opened file pinned to the identity selected by RootedFs.open().
#[napi(namespace = "net")]
pub struct RootedFile { file: Mutex<Option<Arc<StdFile>>>, closed: Arc<AtomicBool> }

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
            use std::os::windows::fs::FileExt;
            let size = file.metadata()?.len();
            if end > size { return Err(io::Error::new(io::ErrorKind::InvalidInput, "range exceeds file size")); }
            let length = usize::try_from(end - start).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "range too large"))?;
            if length > 8 * 1024 * 1024 { return Err(io::Error::new(io::ErrorKind::InvalidInput, "single range read is limited to 8 MiB")); }
            let mut out = vec![0; length];
            let mut offset = 0;
            while offset < length {
                let count = file.seek_read(&mut out[offset..], start + offset as u64)?;
                if count == 0 { return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "file changed during range read")); }
                offset += count;
            }
            Ok(out)
        }).await.map_err(napi_error)?.map_err(napi_error)?;
        Ok(bytes.into())
    }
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
                use std::os::windows::fs::FileExt;
                let wanted = (size - offset).min(65536) as usize;
                let mut out = vec![0; wanted];
                let count = file_for_read.seek_read(&mut out, offset)?;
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
    use std::os::windows::fs::{symlink_dir, symlink_file};
    use std::path::PathBuf;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    fn temp_dir() -> PathBuf {
        let path = std::env::temp_dir().join(format!("alloy-net-rooted-win-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir(&path).unwrap();
        path
    }
    #[test]
    fn rejects_traversal_and_reparse_escape() {
        let root_path = temp_dir();
        let outside_path = temp_dir();
        std::fs::write(outside_path.join("secret"), b"secret").unwrap();
        symlink_file(outside_path.join("secret"), root_path.join("link")).unwrap();
        let root = Root::open(root_path.to_str().unwrap()).unwrap();
        for bad in ["", "../secret", "/secret", "a/../secret", "C:/secret", "foo:bar", "trailing."] {
            assert!(components(bad).is_err(), "accepted {bad}");
        }
        assert!(root.read_file("link").is_err());
        assert_eq!(std::fs::read(outside_path.join("secret")).unwrap(), b"secret");
        std::fs::remove_dir_all(root_path).unwrap();
        std::fs::remove_dir_all(outside_path).unwrap();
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
    fn rejects_dos_device_names_and_win32_normalized_aliases() {
        for bad in [
            "CON", "con.txt", "PRN.log", "AUX", "NUL", "COM1", "LPT9",
            "COM¹", "LPT²", "COM³.txt", "CON .txt", "NUL .data",
            "CONIN$", "CONOUT$.txt",
        ] {
            assert!(components(bad).is_err(), "accepted DOS device alias {bad}");
        }
    }

    #[test]
    fn delete_removes_directory_symlink_without_following_target() {
        let root_path = temp_dir();
        let outside_path = temp_dir();
        std::fs::write(outside_path.join("secret"), b"secret").unwrap();
        symlink_dir(&outside_path, root_path.join("directory-link")).unwrap();
        let root = Root::open(root_path.to_str().unwrap()).unwrap();

        root.delete("directory-link").unwrap();

        assert!(!root_path.join("directory-link").exists());
        assert_eq!(std::fs::read(outside_path.join("secret")).unwrap(), b"secret");
        std::fs::remove_dir_all(root_path).unwrap();
        std::fs::remove_dir_all(outside_path).unwrap();
    }

    #[test]
    fn writes_through_retained_nested_directory_handle() {
        let root_path = temp_dir();
        std::fs::create_dir(root_path.join("nested")).unwrap();
        let root = Root::open(root_path.to_str().unwrap()).unwrap();

        root.write_file("nested/value.txt", b"inside").unwrap();

        assert_eq!(std::fs::read(root_path.join("nested/value.txt")).unwrap(), b"inside");
        std::fs::remove_dir_all(root_path).unwrap();
    }

    #[test]
    fn atomic_replace_does_not_follow_destination_reparse_point() {
        let root_path = temp_dir();
        let outside_path = temp_dir();
        let outside = outside_path.join("secret");
        std::fs::write(&outside, b"secret").unwrap();
        symlink_file(&outside, root_path.join("link")).unwrap();
        let root = Root::open(root_path.to_str().unwrap()).unwrap();
        root.write_file("link", b"safe").unwrap();
        assert_eq!(std::fs::read(&outside).unwrap(), b"secret");
        assert_eq!(std::fs::read(root_path.join("link")).unwrap(), b"safe");
        std::fs::remove_dir_all(root_path).unwrap();
        std::fs::remove_dir_all(outside_path).unwrap();
    }

    #[test]
    fn rejects_nested_parent_directory_reparse_escape() {
        let root_path = temp_dir();
        let outside_path = temp_dir();
        std::fs::write(outside_path.join("secret"), b"secret").unwrap();
        symlink_dir(&outside_path, root_path.join("parent-link")).unwrap();
        let root = Root::open(root_path.to_str().unwrap()).unwrap();

        assert!(root.read_file("parent-link/secret").is_err());
        assert!(root.write_file("parent-link/overwrite", b"unsafe").is_err());
        assert!(!outside_path.join("overwrite").exists());
        assert_eq!(std::fs::read(outside_path.join("secret")).unwrap(), b"secret");

        std::fs::remove_dir(root_path.join("parent-link")).unwrap();
        std::fs::remove_dir_all(root_path).unwrap();
        std::fs::remove_dir_all(outside_path).unwrap();
    }

    #[test]
    fn open_handle_stays_bound_during_concurrent_atomic_path_replacements() {
        use std::os::windows::fs::FileExt;

        let root_path = temp_dir();
        std::fs::write(root_path.join("victim"), b"original").unwrap();
        let root = Root::open(root_path.to_str().unwrap()).unwrap();
        let pinned = root.open_read("victim").unwrap();
        let writer_root = root.clone();

        let writer = std::thread::spawn(move || {
            for index in 0..100 {
                let replacement = format!("replacement-{index}");
                writer_root.write_file("victim", replacement.as_bytes()).unwrap();
            }
        });

        for _ in 0..100 {
            let mut bytes = [0u8; 8];
            let count = pinned.seek_read(&mut bytes, 0).unwrap();
            assert_eq!(count, 8);
            assert_eq!(&bytes, b"original");
            std::thread::yield_now();
        }
        writer.join().unwrap();

        let mut bytes = [0u8; 8];
        assert_eq!(pinned.seek_read(&mut bytes, 0).unwrap(), 8);
        assert_eq!(&bytes, b"original");
        assert_ne!(std::fs::read(root_path.join("victim")).unwrap(), b"original");

        drop(pinned);
        std::fs::remove_dir_all(root_path).unwrap();
    }

}
