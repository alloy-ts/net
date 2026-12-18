//! Cloudflare Worker adapter for the platform-free [`crate::net`] core.
//!
//! Conversion only, like the Axum adapter: `worker::Request` ->
//! [`net::Request`], dispatch, [`net::Response`] -> `worker::Response`.
//! The core environment type is the caller's choice; `worker::Env`
//! itself works as `E` (workers-rs marks it `Send + Sync`, and handler
//! futures are local on wasm32), so bindings are reachable as `c.env`.
//!
//! Bodies stream in both directions. The request body becomes a core
//! stream (the Worker `ReadableStream` is read chunk by chunk), and a
//! streamed core response is written back as a Worker `ReadableStream`.
//!
//! ```ignore
//! #[event(fetch)]
//! async fn fetch(req: worker::Request, env: worker::Env, _ctx: worker::Context)
//!     -> worker::Result<worker::Response>
//! {
//!     alloy_net::worker::dispatch(&app(), req, env).await
//! }
//! ```

use std::sync::Arc;

use bytes::Bytes;
use futures_util::{StreamExt, TryStreamExt};

use crate::body::{Body, StreamError};
use crate::net::{self, Server};

/// The largest request body the adapter accepts.
pub const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

/// Dispatch one Worker fetch event through a core [`Server`].
///
/// Honors the server's handler timeout, racing dispatch against a
/// `setTimeout`-backed [`worker::Delay`]. The timeout covers the
/// dispatch; a streamed body is written after it, so the body is not
/// covered by the handler budget.
pub async fn dispatch<E>(
    app: &Server<E>,
    req: worker::Request,
    env: E,
) -> worker::Result<worker::Response>
where
    E: Send + Sync + 'static,
{
    let request = match convert_request(req).await? {
        Ok(request) => request,
        Err(response) => return Ok(response),
    };
    let env = Arc::new(env);
    let response = match app.timeout_duration() {
        Some(timeout) => {
            app.dispatch_with_timer(request, env, worker::Delay::from(timeout))
                .await
        }
        None => app.dispatch(request, env).await,
    };
    convert_response(response)
}

/// `worker::Request` -> core [`net::Request`]. The inner `Err` is a
/// ready-made 413 response when the body exceeds [`MAX_BODY_BYTES`].
pub async fn convert_request(
    mut req: worker::Request,
) -> worker::Result<Result<net::Request, worker::Response>> {
    let method = req.method().to_string();
    let url = req.url()?.to_string();
    let headers = req.headers().entries().collect::<Vec<_>>();
    let body = if matches!(method.as_str(), "GET" | "HEAD") {
        Body::empty()
    } else {
        // The body is a stream: the cap is enforced while it is read.
        let stream = req.stream()?;
        let chunks = stream.map(|chunk| {
            chunk
                .map(|bytes| Bytes::from(bytes))
                .map_err(|error| StreamError::new(error.to_string()))
        });
        Body::stream(crate::body::limited(chunks, MAX_BODY_BYTES))
    };
    let mut request = net::Request::new(&method, &url);
    request.headers = headers;
    request.body = body;
    Ok(Ok(request))
}

/// Buffered or streamed [`net::Response`] -> `worker::Response`.
/// Duplicate headers are appended; HEAD content-length is preserved.
pub fn convert_response(response: net::Response) -> worker::Result<worker::Response> {
    let headers = worker::Headers::new();
    for (name, value) in &response.headers {
        // Hop-by-hop / framing headers belong to the platform.
        if matches!(
            name.to_ascii_lowercase().as_str(),
            "content-length" | "transfer-encoding" | "connection"
        ) {
            continue;
        }
        headers.append(name, value)?;
    }
    if let Some(length) = response.head_content_length {
        headers.set("content-length", &length.to_string())?;
    }
    let builder = worker::Response::builder()
        .with_status(response.status)
        .with_headers(headers);
    match response.body {
        Body::Buffered(bytes) => Ok(builder.fixed(bytes.to_vec())),
        Body::Stream(stream) => {
            let source = stream.take().unwrap_or_else(crate::body::empty_stream);
            let stream = source.map_err(|error| worker::Error::RustError(error.to_string()));
            Ok(builder.from_stream(stream)?)
        }
    }
}
