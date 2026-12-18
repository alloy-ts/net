//! Static file serving for the native adapter.
//!
//! This is deliberately not in `crate::middleware`: it touches the
//! filesystem, so it cannot be platform-free. Worker/JS static
//! serving is a gap (Workers assets / downstream), not faked here.
//!
//! Paths are canonicalized and confined to the root directory, so
//! `..` and symlink escapes fall through to the next handler (which
//! usually 404s). A directory request serves its `index.html`.
//!
//! The file is streamed from disk: it is read in chunks as the
//! response is written, so a large file never has to exist in memory
//! as a whole.

use std::path::{Path, PathBuf};

use bytes::Bytes;
use tokio::io::AsyncReadExt;

use crate::body::{Body, StreamError};
use crate::middleware::{HandlerFn, Middleware, wrap};
use crate::net::{Context, Response};

fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("html") => "text/html; charset=UTF-8",
        Some("css") => "text/css; charset=UTF-8",
        Some("js" | "mjs") => "text/javascript; charset=UTF-8",
        Some("json") => "application/json",
        Some("yaml" | "yml") => "application/yaml",
        Some("txt" | "md") => "text/plain; charset=UTF-8",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("svg") => "image/svg+xml",
        Some("ico") => "image/x-icon",
        Some("wasm") => "application/wasm",
        _ => "application/octet-stream",
    }
}

const MAX_STATIC_BYTES: u64 = 16 * 1024 * 1024;

/// The chunk size the file is read in.
const CHUNK_BYTES: usize = 64 * 1024;

/// Resolve a request path to a file under `root`, or `None` when the
/// path escapes the root, does not exist, or is too large.
fn resolve(root: &Path, request_path: &str) -> Option<PathBuf> {
    let decoded = crate::router::try_decode(request_path);
    let relative = decoded.trim_start_matches('/');
    let candidate = if relative.is_empty() {
        root.join("index.html")
    } else {
        root.join(relative)
    };
    let resolved = candidate.canonicalize().ok()?;
    let resolved = if resolved.is_dir() {
        resolved.join("index.html").canonicalize().ok()?
    } else {
        resolved
    };
    if !resolved.starts_with(root) || !resolved.is_file() {
        return None;
    }
    let metadata = std::fs::metadata(&resolved).ok()?;
    if metadata.len() > MAX_STATIC_BYTES {
        return None;
    }
    Some(resolved)
}

/// Serve one file as a streamed response.
async fn serve_file(root: &Path, request_path: &str) -> Option<Response> {
    let root = root.to_path_buf();
    let request_path = request_path.to_owned();
    let resolved = tokio::task::spawn_blocking(move || resolve(&root, request_path.as_str()))
        .await
        .ok()
        .flatten()?;
    let length = std::fs::metadata(&resolved).ok()?.len();
    let file = tokio::fs::File::open(&resolved).await.ok()?;
    // The file is read in chunks as the response is written.
    let stream = futures_util::stream::unfold(file, |mut file| async move {
        let mut buffer = vec![0u8; CHUNK_BYTES];
        match file.read(&mut buffer).await {
            Ok(0) => None,
            Ok(read) => {
                buffer.truncate(read);
                Some((Ok(Bytes::from(buffer)), file))
            }
            Err(error) => Some((Err(StreamError::new(error.to_string())), file)),
        }
    });
    let mut response = Response::new(200, Body::stream(Box::pin(stream)))
        .header("content-type", content_type(&resolved));
    // A HEAD response has no body, but it still has the length the GET
    // would have had.
    response.head_content_length = Some(length as usize);
    Some(response)
}

/// Serve files under `root` (canonicalized at construction; an
/// unusable root makes every request fall through). Mount with
/// `app.layer("/*", serve_static("public"))` or under a prefix with
/// `app.layer("/static/*", ...)` — note the full request path is
/// resolved under `root`, so prefix mounts serve `root/static/...`
/// unless the root is chosen accordingly.
pub fn serve_static<E: Send + Sync + 'static>(root: impl Into<PathBuf>) -> Middleware<E> {
    let root = root.into().canonicalize().ok();
    wrap(move |ctx: Context<E>, inner: HandlerFn<E>| {
        let root = root.clone();
        async move {
            if matches!(ctx.req.method.as_str(), "GET" | "HEAD")
                && let Some(root) = root
            {
                let path = ctx.req.path.clone();
                if let Some(response) = serve_file(&root, &path).await {
                    return Ok(response);
                }
            }
            inner.call(ctx, crate::net::Next::empty()).await
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::{Next, Request, Server};
    use std::sync::Arc;

    #[tokio::test]
    async fn serves_confined_files_and_falls_through() {
        let dir = std::env::temp_dir().join(format!(
            "alloy-net-serve-static-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("index.html"), "<h1>hi</h1>").unwrap();
        std::fs::write(dir.join("data.json"), "{}").unwrap();

        let app = Server::new();
        app.layer("/*", serve_static(dir.clone()));
        app.get("/*", |c: Context<()>, _next: Next<()>| async move {
            Ok(c.text("missing", 404))
        });

        let index = app
            .dispatch(Request::new("GET", "http://localhost/"), Arc::new(()))
            .await;
        assert_eq!(index.status, 200);
        assert!(index.is_stream());
        assert_eq!(index.read_text().await.unwrap(), "<h1>hi</h1>");

        let json = app
            .dispatch(
                Request::new("GET", "http://localhost/data.json"),
                Arc::new(()),
            )
            .await;
        assert_eq!(json.status, 200);
        assert!(
            json.headers
                .iter()
                .any(|(name, value)| name == "content-type" && value == "application/json")
        );

        let escape = app
            .dispatch(
                Request::new("GET", "http://localhost/../Cargo.toml"),
                Arc::new(()),
            )
            .await;
        assert_eq!(escape.status, 404);

        std::fs::remove_dir_all(&dir).ok();
    }
}
