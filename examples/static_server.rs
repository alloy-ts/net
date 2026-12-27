//! Local static file server on the Rust core.
//!
//! Run: `cargo run --example static_server -- [dir]` (PORT env, default 3000).
//! Defaults to `examples/static`. Paths are canonicalized and confined to
//! the chosen directory, so `..` and symlink escapes return 404.

use std::path::{Path, PathBuf};

use alloy_net::net::{Context, Next, Response};
use alloy_net::Server;

struct Env {
    root: PathBuf,
}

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

fn serve_file(root: &Path, request_path: &str) -> Option<Response> {
    let relative = request_path.trim_start_matches('/');
    let candidate = if relative.is_empty() {
        root.join("index.html")
    } else {
        root.join(relative)
    };
    let resolved = candidate.canonicalize().ok()?;
    if !resolved.starts_with(root) || !resolved.is_file() {
        return None;
    }
    let body = std::fs::read(&resolved).ok()?;
    Some(Response::new(200, body).header("content-type", content_type(&resolved)))
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let dir = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "examples/static".into());
    let root = PathBuf::from(&dir)
        .canonicalize()
        .map_err(|error| std::io::Error::new(error.kind(), format!("static dir {dir}: {error}")))?;

    let app = Server::new();
    app.get("/*", |c: Context<Env>, _next: Next<Env>| async move {
        Ok(serve_file(&c.env.root, &c.req.path).unwrap_or_else(|| c.text("missing", 404)))
    });

    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(3000);
    println!("serving {} on http://127.0.0.1:{port}", root.display());
    alloy_net::native::serve(app, Env { root }, "127.0.0.1", port).await
}
