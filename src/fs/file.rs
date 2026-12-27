//! NAPI bindings for the `File` class.
//!
//! Constructor `new(urlOrPath, options?)` supports string path, file URL string, or URL object.
//! Supports pointing to a location on disk where a file does not exist.
//! Supports `.exists()`, `.write()`, `.delete({ recursive?: boolean })`, `.text()`, `.json()`,
//! `.bytes()`, `.arrayBuffer()`, `.stream()`.
//! Default MIME type is `"text/plain;charset=utf-8"`, overridable by passing RequestOpts from src/request.rs.

use napi::Status;
use napi::bindgen_prelude::*;
use napi_derive::napi;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::request::RequestOpts;

/// Return the file length. A missing path is a valid zero-length File
/// target (the constructor intentionally permits paths that do not yet
/// exist); other metadata failures must remain observable to callers.
fn file_size(path: &Path) -> io::Result<f64> {
    file_size_from_metadata(fs::metadata(path))
}

fn file_size_from_metadata(metadata: io::Result<fs::Metadata>) -> io::Result<f64> {
    match metadata {
        Ok(metadata) => Ok(metadata.len() as f64),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(0.0),
        Err(error) => Err(error),
    }
}

/// Options for file deletion.
#[napi(object, namespace = "net")]
#[derive(Default)]
pub struct DeleteOptions {
    pub recursive: Option<bool>,
}

/// Web & Bun compatible File object pointing to disk paths.
///
/// @deprecated This class uses ambient filesystem paths. Prefer RootedFs,
/// which requires an explicit root capability and rejects symlink traversal.
#[napi(namespace = "net")]
pub struct File {
    path: PathBuf,
    mime_type: String,
}

#[napi(namespace = "net")]
impl File {
    #[napi(constructor)]
    pub fn new(
        url_or_path: Either<String, Object>,
        options: Option<RequestOpts>,
    ) -> napi::Result<Self> {
        let path_str = match url_or_path {
            Either::A(s) => s,
            Either::B(obj) => obj.get_named_property::<String>("href")?,
        };
        let path = if path_str.starts_with("file:") {
            url::Url::parse(&path_str)
                .map_err(|e| napi::Error::from_reason(e.to_string()))?
                .to_file_path()
                .map_err(|_| napi::Error::from_reason("invalid file URL"))?
        } else {
            if path_str.contains("://") {
                return Err(napi::Error::from_reason("expected a file URL"));
            }
            PathBuf::from(path_str)
        };

        let mut mime_type = "text/plain;charset=utf-8".to_string();
        if let Some(opts) = options {
            if let Some(headers) = opts.headers
                && let Some((_, value)) = headers
                    .into_iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case("content-type"))
            {
                mime_type = value;
            }
            if let Some(value) = opts.r#type {
                mime_type = value;
            }
        }

        Ok(File { path, mime_type })
    }

    #[napi(getter)]
    pub fn name(&self) -> String {
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default()
    }

    #[napi(getter)]
    pub fn size(&self) -> napi::Result<f64> {
        file_size(&self.path).map_err(|error| {
            napi::Error::new(
                Status::GenericFailure,
                format!("failed to read file metadata: {error}"),
            )
        })
    }

    #[napi(getter, js_name = "type")]
    pub fn mime_type(&self) -> String {
        self.mime_type.clone()
    }

    /// Check if the file exists on disk.
    #[napi]
    pub async fn exists(&self) -> napi::Result<bool> {
        Ok(self.path.exists())
    }

    /// Read file content as UTF-8 string.
    #[napi]
    pub async fn text(&self) -> napi::Result<String> {
        Ok(String::from_utf8_lossy(&self.bytes().await?).into_owned())
    }

    /// Read and parse file content as JSON.
    #[napi(js_name = "json")]
    pub async fn parse_json(&self) -> napi::Result<serde_json::Value> {
        let content = self.text().await?;
        serde_json::from_str(&content).map_err(|e| {
            napi::Error::new(Status::GenericFailure, format!("failed to parse json: {e}"))
        })
    }

    /// Read file content as Buffer / ArrayBuffer.
    #[napi]
    pub async fn bytes(&self) -> napi::Result<Buffer> {
        let b = tokio::fs::read(&self.path).await.map_err(|e| {
            napi::Error::new(Status::GenericFailure, format!("failed to read file: {e}"))
        })?;
        Ok(b.into())
    }

    #[napi(js_name = "arrayBuffer")]
    pub async fn array_buffer(&self) -> napi::Result<Buffer> {
        self.bytes().await
    }

    /// Return a Web ReadableStream synchronously; read disk in bounded chunks.
    #[napi]
    pub fn stream<'env>(&self, env: &'env Env) -> napi::Result<ReadableStream<'env, Buffer>> {
        use futures::StreamExt;
        use tokio::io::AsyncReadExt;
        let stream = futures::stream::try_unfold(
            (None::<tokio::fs::File>, self.path.clone()),
            |(file, path)| async move {
                let mut file = match file {
                    Some(file) => file,
                    None => tokio::fs::File::open(&path)
                        .await
                        .map_err(|e| napi::Error::from_reason(e.to_string()))?,
                };
                let mut bytes = vec![0; 65536];
                let n = file
                    .read(&mut bytes)
                    .await
                    .map_err(|e| napi::Error::from_reason(e.to_string()))?;
                if n == 0 {
                    return Ok(None);
                }
                bytes.truncate(n);
                Ok(Some((Buffer::from(bytes), (Some(file), path))))
            },
        )
        .boxed();
        ReadableStream::new(env, stream)
    }

    /// Write content to the file.
    #[napi]
    pub async fn write(&self, data: Either<String, Buffer>) -> napi::Result<u32> {
        let bytes = match data {
            Either::A(s) => s.into_bytes(),
            Either::B(b) => b.to_vec(),
        };
        if let Some(parent) = self.path.parent()
            && !parent.exists()
        {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| napi::Error::from_reason(e.to_string()))?;
        }
        tokio::fs::write(&self.path, &bytes).await.map_err(|e| {
            napi::Error::new(Status::GenericFailure, format!("failed to write file: {e}"))
        })?;
        Ok(bytes.len() as u32)
    }

    /// Delete file or directory.
    #[napi]
    pub fn delete(&self, options: Option<DeleteOptions>) -> napi::Result<()> {
        let recursive = options.and_then(|o| o.recursive).unwrap_or(false);
        if self.path.is_dir() {
            if recursive {
                fs::remove_dir_all(&self.path).map_err(|e| {
                    napi::Error::new(Status::GenericFailure, format!("delete failed: {e}"))
                })?;
            } else {
                fs::remove_dir(&self.path).map_err(|e| {
                    napi::Error::new(Status::GenericFailure, format!("delete failed: {e}"))
                })?;
            }
        } else if self.path.exists() {
            fs::remove_file(&self.path).map_err(|e| {
                napi::Error::new(Status::GenericFailure, format!("delete failed: {e}"))
            })?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_FILE: AtomicU64 = AtomicU64::new(0);

    fn temp_path() -> PathBuf {
        std::env::temp_dir().join(format!(
            "alloy-net-file-size-{}-{}",
            std::process::id(),
            NEXT_FILE.fetch_add(1, Ordering::Relaxed)
        ))
    }

    #[test]
    fn missing_file_has_zero_size() {
        let path = temp_path();
        assert_eq!(file_size(&path).unwrap(), 0.0);
    }

    #[test]
    fn existing_file_reports_its_size() {
        let path = temp_path();
        fs::write(&path, b"abc").unwrap();
        let result = file_size(&path);
        fs::remove_file(&path).unwrap();
        assert_eq!(result.unwrap(), 3.0);
    }

    #[test]
    fn metadata_failures_other_than_not_found_are_preserved() {
        let error = io::Error::new(io::ErrorKind::PermissionDenied, "denied");
        let result = file_size_from_metadata(Err(error));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    }
}
