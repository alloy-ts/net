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
use std::path::PathBuf;

use crate::request::RequestOpts;

/// Options for file deletion.
#[napi(object, namespace = "net")]
#[derive(Default)]
pub struct DeleteOptions {
    pub recursive: Option<bool>,
}

/// Web & Bun compatible File object pointing to disk paths.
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
        match fs::metadata(&self.path) {
            Ok(metadata) => Ok(metadata.len() as f64),
            // A not-yet-created File is a supported state; preserve its
            // zero-size behavior without hiding permission/I/O failures.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0.0),
            Err(error) => Err(napi::Error::new(
                Status::GenericFailure,
                format!("failed to read file metadata: {error}"),
            )),
        }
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
    use super::File;

    #[test]
    fn size_preserves_missing_file_semantics() {
        let path = std::env::temp_dir().join(format!(
            "alloy-net-file-size-missing-{}",
            std::process::id()
        ));
        let file = File {
            path,
            mime_type: "text/plain".to_owned(),
        };
        assert_eq!(file.size().unwrap(), 0.0);
    }
}
