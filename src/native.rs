//! Axum adapter for the platform-free [`crate::net::Stack`].
//!
//! Conversion only: Axum request -> core request -> dispatch -> Axum
//! response. All routing and middleware semantics live in the core.
//!
//! Bodies stream in both directions. The request body is handed to the
//! core as a stream, so the handler decides how much of it to read;
//! the response body is written as the core produces it, so a large
//! body never has to exist in memory as a whole. The 16 MiB cap still
//! applies: a request body that declares more than the cap is refused
//! with a 413 before dispatch, and a body that grows past the cap
//! without declaring it fails the stream.

use std::sync::Arc;

use axum::Router;
use axum::body::Body as AxumBody;
use axum::extract::{Request as AxumRequest, State};
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum::response::Response as AxumResponse;
use axum::routing::any;
use futures_util::StreamExt;

use crate::body::{Body, BoxByteStream, StreamError};
use crate::net::{Request, Stack};

/// The largest request body the adapter accepts.
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

struct App<E> {
    stack: Stack<E>,
    env: Arc<E>,
}

/// An Axum router serving `stack` with environment `env`.
pub fn router<E: Send + Sync + 'static>(stack: Stack<E>, env: E) -> Router {
    Router::new()
        .fallback(any(dispatch::<E>))
        .with_state(Arc::new(App {
            stack,
            env: Arc::new(env),
        }))
}

/// The server: listener hosting a stack. Stack routes, server listens.
pub struct Server<E> {
    stack: Stack<E>,
    env: E,
    host: String,
    port: u16,
}

impl<E: Send + Sync + 'static> Server<E> {
    pub fn new(stack: Stack<E>, env: E, host: impl Into<String>, port: u16) -> Self {
        Self {
            stack,
            env,
            host: host.into(),
            port,
        }
    }

    /// Bind and serve until the process is stopped.
    pub async fn start(self) -> std::io::Result<()> {
        self.start_with_shutdown(std::future::pending()).await
    }

    /// Bind and serve until `shutdown` resolves, then drain.
    pub async fn start_with_shutdown(
        self,
        shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> std::io::Result<()> {
        let listener = tokio::net::TcpListener::bind((self.host.as_str(), self.port)).await?;
        axum::serve(listener, router(self.stack, self.env))
            .with_graceful_shutdown(shutdown)
            .await
    }
}

/// Serve `stack` on `host:port` until the process is stopped.
pub async fn serve<E: Send + Sync + 'static>(
    stack: Stack<E>,
    env: E,
    host: &str,
    port: u16,
) -> std::io::Result<()> {
    Server::new(stack, env, host, port).start().await
}

/// Serve until `shutdown` resolves, then drain in-flight requests.
pub async fn serve_with_shutdown<E: Send + Sync + 'static>(
    stack: Stack<E>,
    env: E,
    host: &str,
    port: u16,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    Server::new(stack, env, host, port)
        .start_with_shutdown(shutdown)
        .await
}

async fn dispatch<E: Send + Sync + 'static>(
    State(app): State<Arc<App<E>>>,
    request: AxumRequest,
) -> AxumResponse {
    let (parts, body) = request.into_parts();
    if declared_too_large(&parts.headers) {
        return error(StatusCode::PAYLOAD_TOO_LARGE);
    }
    let host = parts
        .headers
        .get(axum::http::header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("localhost");
    let path_and_query = parts
        .uri
        .path_and_query()
        .map_or("/", |value| value.as_str());
    let mut net_request = Request::new(
        parts.method.as_str(),
        &format!("http://{host}{path_and_query}"),
    );
    net_request.path = parts.uri.path().to_owned();
    net_request.headers = parts
        .headers
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_owned(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect();
    // The request body is a stream: the handler reads what it needs.
    let chunks = body
        .into_data_stream()
        .map(|chunk| chunk.map_err(|error| StreamError::new(error.to_string())));
    net_request.body = Body::stream(crate::body::limited(chunks, MAX_BODY_BYTES));

    let head = net_request.method.eq_ignore_ascii_case("HEAD");
    // Handler timeout is opt-in on the core server; the timer lives
    // here in the adapter, never in the platform-free core.
    let deadline = app
        .stack
        .timeout_duration()
        .map(|timeout| tokio::time::Instant::now() + timeout);
    let response = match deadline {
        Some(deadline) => {
            app.stack
                .dispatch_with_timer(
                    net_request,
                    app.env.clone(),
                    tokio::time::sleep_until(deadline),
                )
                .await
        }
        None => app.stack.dispatch(net_request, app.env.clone()).await,
    };
    let status = StatusCode::from_u16(response.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut builder = AxumResponse::builder().status(status);
    let mut declared_length = None;
    for (name, value) in &response.headers {
        if name.eq_ignore_ascii_case("content-length") {
            declared_length = value.parse::<usize>().ok();
            continue;
        }
        if name.eq_ignore_ascii_case("transfer-encoding") || name.eq_ignore_ascii_case("connection")
        {
            continue;
        }
        let (Ok(name), Ok(value)) = (
            HeaderName::try_from(name.as_str()),
            HeaderValue::try_from(value.as_str()),
        ) else {
            return error(StatusCode::INTERNAL_SERVER_ERROR);
        };
        builder = builder.header(name, value);
    }
    if head && status != StatusCode::NO_CONTENT && status != StatusCode::NOT_MODIFIED {
        builder = builder.header(
            axum::http::header::CONTENT_LENGTH,
            declared_length
                .or(response.head_content_length)
                .unwrap_or(0)
                .to_string(),
        );
    }
    // The response body is written as it is produced.
    let body = match response.body {
        Body::Buffered(bytes) => AxumBody::from(bytes),
        Body::Stream(stream) => {
            let source = stream.take().unwrap_or_else(crate::body::empty_stream);
            match deadline {
                Some(deadline) => AxumBody::from_stream(until(source, deadline)),
                None => AxumBody::from_stream(source),
            }
        }
    };
    builder
        .body(body)
        .unwrap_or_else(|_| error(StatusCode::INTERNAL_SERVER_ERROR))
}

/// Whether the request declares a body larger than the cap.
fn declared_too_large(headers: &axum::http::HeaderMap) -> bool {
    headers
        .get_all(axum::http::header::CONTENT_LENGTH)
        .iter()
        .any(|value| {
            value
                .to_str()
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
                .is_some_and(|length| length > MAX_BODY_BYTES as u64)
        })
}

/// A byte stream that stops when the handler deadline passes.
///
/// The handler timeout covers stream production too: a body that is
/// still producing chunks when the budget runs out fails the stream
/// instead of running forever.
fn until(stream: BoxByteStream, deadline: tokio::time::Instant) -> BoxByteStream {
    let stream = stream;
    Box::pin(futures_util::stream::unfold(
        (stream, false),
        move |(mut stream, stopped)| async move {
            if stopped {
                return None;
            }
            let next = tokio::time::timeout_at(deadline, stream.next()).await;
            match next {
                Ok(Some(chunk)) => Some((chunk, (stream, false))),
                Ok(None) => None,
                Err(_) => Some((
                    Err(StreamError::new(
                        "response stream exceeded the handler timeout",
                    )),
                    (stream, true),
                )),
            }
        },
    ))
}

fn error(status: StatusCode) -> AxumResponse {
    AxumResponse::builder()
        .status(status)
        .body(AxumBody::empty())
        .expect("valid error response")
}
