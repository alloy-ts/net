//! Axum adapter for the platform-free [`crate::net::Server`].
//!
//! Conversion only: Axum request -> core request -> dispatch -> Axum
//! response. All routing and middleware semantics live in the core.

use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Request as AxumRequest, State};
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum::response::Response as AxumResponse;
use axum::routing::any;

use crate::net::{Request, Server};

const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

struct App<E> {
    server: Server<E>,
    env: Arc<E>,
}

/// An Axum router serving `server` with environment `env`.
pub fn router<E: Send + Sync + 'static>(server: Server<E>, env: E) -> Router {
    Router::new()
        .fallback(any(dispatch::<E>))
        .with_state(Arc::new(App {
            server,
            env: Arc::new(env),
        }))
}

/// Serve `server` on `host:port` until the process is stopped.
pub async fn serve<E: Send + Sync + 'static>(
    server: Server<E>,
    env: E,
    host: &str,
    port: u16,
) -> std::io::Result<()> {
    serve_with_shutdown(server, env, host, port, std::future::pending()).await
}

/// Serve until `shutdown` resolves, then drain in-flight requests.
pub async fn serve_with_shutdown<E: Send + Sync + 'static>(
    server: Server<E>,
    env: E,
    host: &str,
    port: u16,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind((host, port)).await?;
    axum::serve(listener, router(server, env))
        .with_graceful_shutdown(shutdown)
        .await
}

async fn dispatch<E: Send + Sync + 'static>(
    State(app): State<Arc<App<E>>>,
    request: AxumRequest,
) -> AxumResponse {
    let (parts, body) = request.into_parts();
    let bytes = match to_bytes(body, MAX_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => return error(StatusCode::PAYLOAD_TOO_LARGE),
    };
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
    net_request.body = bytes.to_vec();

    let head = net_request.method.eq_ignore_ascii_case("HEAD");
    // Handler timeout is opt-in on the core server; the timer lives
    // here in the adapter, never in the platform-free core.
    let response = match app.server.timeout_duration() {
        Some(timeout) => {
            app.server
                .dispatch_with_timer(net_request, app.env.clone(), tokio::time::sleep(timeout))
                .await
        }
        None => app.server.dispatch(net_request, app.env.clone()).await,
    };
    let status = StatusCode::from_u16(response.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut builder = AxumResponse::builder().status(status);
    let mut declared_length = None;
    for (name, value) in &response.headers {
        if name.eq_ignore_ascii_case("content-length") {
            declared_length = value.parse::<usize>().ok();
            continue;
        }
        if name.eq_ignore_ascii_case("transfer-encoding")
            || name.eq_ignore_ascii_case("connection")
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
                .unwrap_or(response.body.len())
                .to_string(),
        );
    }
    builder
        .body(Body::from(response.body))
        .unwrap_or_else(|_| error(StatusCode::INTERNAL_SERVER_ERROR))
}

fn error(status: StatusCode) -> AxumResponse {
    AxumResponse::builder()
        .status(status)
        .body(Body::empty())
        .expect("valid error response")
}
