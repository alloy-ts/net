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

use std::future::{IntoFuture, pending};
use std::sync::Arc;

use axum::Router;
use axum::body::Body as AxumBody;
use axum::extract::{Request as AxumRequest, State};
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum::response::Response as AxumResponse;
use axum::routing::any;
use futures_util::StreamExt;

use crate::active_slot::{CoreServer, LifecycleState, ReloadError, guard_response};
use crate::body::{Body, BoxByteStream, StreamError};
use crate::context::Context;
use crate::middleware::Middleware;
use crate::net::{Handler, Next, Request, Stack};
use crate::overlay::{ServeOptions, ServePatch};

/// The largest request body the adapter accepts.
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

struct App<E> {
    core: Arc<CoreServer<E, ServeOptions<E>>>,
    env: Arc<E>,
    drain_cutoff: Option<tokio::sync::watch::Receiver<bool>>,
}

/// An Axum router serving `stack` with environment `env`.
pub fn router<E: Send + Sync + 'static>(stack: Stack<E>, env: E) -> Router {
    Router::new()
        .fallback(any(dispatch::<E>))
        .with_state(Arc::new(App {
            core: Arc::new(CoreServer::new(stack.snapshot(), None, "127.0.0.1", 0)),
            env: Arc::new(env),
            drain_cutoff: None,
        }))
        .layer(axum::middleware::from_fn(normalize_head_response_body))
}

async fn normalize_head_response_body(
    request: AxumRequest,
    next: axum::middleware::Next,
) -> AxumResponse {
    let head = request.method().as_str().eq_ignore_ascii_case("HEAD");
    let mut response = next.run(request).await;
    if head {
        // Axum's route future empties a HEAD body after its length check;
        // restore an unknown-size empty stream so Hyper doesn't add CL: 0.
        *response.body_mut() = AxumBody::from_stream(crate::body::empty_stream_unknown_size());
    }
    response
}

/// The server: listener hosting a stack. Stack routes, server listens.
/// Listener state lives here, never on the stack: two servers from
/// one stack bind and reload independently. The supplied stack is
/// snapshotted, never mutated.
pub struct Server<E> {
    core: Arc<CoreServer<E, ServeOptions<E>>>,
    env: Arc<E>,
    drain_timeout: std::time::Duration,
}

impl<E: Send + Sync + 'static> Server<E> {
    pub fn new(stack: Stack<E>, env: E, host: impl Into<String>, port: u16) -> Self {
        Self {
            core: Arc::new(CoreServer::new(stack.snapshot(), None, host, port)),
            env: Arc::new(env),
            drain_timeout: std::time::Duration::from_secs(30),
        }
    }

    /// Graceful drain bound after shutdown (default 30s).
    pub fn drain_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.drain_timeout = timeout;
        self
    }

    pub fn from_options(options: ServeOptions<E>, env: E) -> Self {
        let (host, port) = {
            let (host, port) = options.host_port();
            (host.to_owned(), port)
        };
        let stack = options.compile_ref();
        Self {
            core: Arc::new(CoreServer::new(stack, Some(Arc::new(options)), host, port)),
            env: Arc::new(env),
            drain_timeout: std::time::Duration::from_secs(30),
        }
    }

    pub fn version(&self) -> u64 {
        self.core.slot.version()
    }

    /// Current immutable stack snapshot; identity changes on reload.
    pub fn stack(&self) -> Stack<E> {
        self.core.slot.current_stack()
    }

    pub fn port(&self) -> u16 {
        self.core.listener_snapshot().port()
    }

    pub fn host(&self) -> String {
        self.core.listener_snapshot().host
    }

    /// Imperative registration as a generation transaction: recorded
    /// in the config snapshot (overlay) or layered over a snapshot
    /// copy (direct stack, supplied stack unmutated).
    pub fn register_route(
        &self,
        method: &str,
        path: impl Into<String>,
        handler: impl Handler<E> + 'static,
    ) -> Result<u64, ReloadError> {
        let path = path.into();
        let handler: Arc<dyn Handler<E>> = Arc::new(handler);
        let method = method.to_ascii_uppercase();
        self.core
            .slot
            .transact(|generation| match &generation.config {
                Some(config) => {
                    let mut next = config.as_ref().clone();
                    next.imperative_route(method.clone(), path.clone(), handler.clone());
                    Ok((
                        next.try_compile_ref().map_err(ReloadError::Invalid)?,
                        Some(Arc::new(next)),
                    ))
                }
                None => {
                    let builder = generation.stack.snapshot();
                    builder
                        .try_add(&method, &path, handler.clone())
                        .map_err(|error| ReloadError::Invalid(error.to_string()))?;
                    Ok((builder.snapshot(), None))
                }
            })
    }

    pub fn get(
        &self,
        path: impl Into<String>,
        handler: impl Handler<E> + 'static,
    ) -> Result<u64, ReloadError> {
        self.register_route("GET", path, handler)
    }

    pub fn post(
        &self,
        path: impl Into<String>,
        handler: impl Handler<E> + 'static,
    ) -> Result<u64, ReloadError> {
        self.register_route("POST", path, handler)
    }

    pub fn use_middleware(&self, middleware: Middleware<E>) -> Result<u64, ReloadError> {
        self.core
            .slot
            .transact(|generation| match &generation.config {
                Some(config) => {
                    let mut next = config.as_ref().clone();
                    next.register_middleware(middleware.clone());
                    Ok((
                        next.try_compile_ref().map_err(ReloadError::Invalid)?,
                        Some(Arc::new(next)),
                    ))
                }
                None => {
                    let builder = generation.stack.snapshot();
                    builder.layer("/*", middleware.clone());
                    Ok((builder.snapshot(), None))
                }
            })
    }

    /// Reload transaction: validate address, merge against latest
    /// committed snapshot, compile, publish. Failure leaves the old
    /// generation serving; success returns the new version without
    /// waiting for drain. Direct-stack servers throw NoOverlayBase.
    pub fn reload(&self, patch: ServePatch<E>) -> Result<u64, ReloadError> {
        let host = patch.host.clone();
        let port = patch.port.clone();
        self.core.reload(&host, &port, |generation| {
            let config = generation
                .config
                .as_ref()
                .ok_or(ReloadError::NoOverlayBase)?;
            let next = config.merged(patch.clone());
            Ok((
                next.try_compile_ref().map_err(ReloadError::Invalid)?,
                Some(Arc::new(next)),
            ))
        })
    }

    /// In-process dispatch against the current generation.
    pub async fn fetch(&self, req: Request) -> crate::net::Response {
        self.core.slot.dispatch(req, self.env.clone()).await
    }

    /// Bind and serve until the process is stopped.
    pub async fn start(&self) -> std::io::Result<()> {
        self.start_with_shutdown(std::future::pending()).await
    }

    /// Bind and serve until `shutdown` resolves, then drain.
    pub async fn start_with_shutdown(
        &self,
        shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> std::io::Result<()> {
        let snapshot = {
            let mut guard = self
                .core
                .lifecycle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.state != LifecycleState::Idle {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "server already started",
                ));
            }
            if guard.address_reload_pending {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "reload in progress; retry start",
                ));
            }
            guard.state = LifecycleState::Binding;
            guard.clone()
        };
        let bind_result = match snapshot.host.parse::<std::net::IpAddr>() {
            Ok(host) => tokio::net::TcpListener::bind((host, snapshot.configured_port)).await,
            Err(error) => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("host must be an IP literal: {error}"),
            )),
        };
        let listener = match bind_result {
            Ok(listener) => listener,
            Err(error) => {
                let mut guard = self
                    .core
                    .lifecycle
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.state = LifecycleState::Idle;
                guard.bound_port = None;
                return Err(error);
            }
        };
        {
            let mut guard = self
                .core
                .lifecycle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.bound_port = listener.local_addr().ok().map(|addr| addr.port());
            guard.state = LifecycleState::Listening;
        }
        let core = self.core.clone();
        let shutdown = async move {
            shutdown.await;
            let mut guard = core
                .lifecycle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.state == LifecycleState::Listening {
                guard.state = LifecycleState::Stopping;
            }
        };
        let (cutoff_tx, cutoff_rx) = tokio::sync::watch::channel(false);
        let app = Router::new()
            .fallback(any(dispatch::<E>))
            .with_state(Arc::new(App {
                core: self.core.clone(),
                env: self.env.clone(),
                drain_cutoff: Some(cutoff_rx),
            }))
            .layer(axum::middleware::from_fn(normalize_head_response_body));
        let (drain_tx, drain_rx) = tokio::sync::oneshot::channel::<()>();
        let shutdown = async move {
            shutdown.await;
            let _ = drain_tx.send(());
        };
        let serve = axum::serve(listener, app)
            .with_graceful_shutdown(shutdown)
            .into_future();
        tokio::pin!(serve);
        let timeout_cutoff = cutoff_tx;
        let result = tokio::select! {
            result = &mut serve => result,
            _ = async {
                let _ = drain_rx.await;
                tokio::time::sleep(self.drain_timeout).await;
                timeout_cutoff.send_replace(true);
            } => Ok(()),
        };
        let mut guard = self
            .core
            .lifecycle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.state = LifecycleState::Idle;
        guard.bound_port = None;
        result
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
    // One generation lease for the whole request, held through the
    // response body by guard_response below.
    let lease = app.core.slot.load();
    let stack = lease.generation().stack.clone();
    let deadline = stack
        .timeout_duration()
        .map(|timeout| tokio::time::Instant::now() + timeout);
    let dispatch = async {
        match deadline {
            Some(deadline) => {
                stack
                    .dispatch_with_timer(
                        net_request,
                        app.env.clone(),
                        tokio::time::sleep_until(deadline),
                    )
                    .await
            }
            None => stack.dispatch(net_request, app.env.clone()).await,
        }
    };
    let response = match app.drain_cutoff.clone() {
        Some(cutoff) => tokio::select! {
            biased;
            _ = wait_for_cutoff(cutoff) => return error(StatusCode::SERVICE_UNAVAILABLE),
            response = dispatch => response,
        },
        None => dispatch.await,
    };
    let response = guard_response(response, lease);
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
    if head
        && status != StatusCode::NO_CONTENT
        && status != StatusCode::NOT_MODIFIED
        && let Some(length) = declared_length
    {
        builder = builder.header(axum::http::header::CONTENT_LENGTH, length.to_string());
    }
    // An empty body with unknown size prevents Hyper from inventing
    // Content-Length: 0 when the handler supplied no explicit length.
    let body = if head {
        AxumBody::from_stream(crate::body::empty_stream_unknown_size())
    } else if status == StatusCode::NO_CONTENT || status == StatusCode::NOT_MODIFIED {
        AxumBody::empty()
    } else {
        match response.body {
            Body::Buffered(bytes) => AxumBody::from(bytes),
            Body::Stream(stream) => {
                let source = stream.take().unwrap_or_else(crate::body::empty_stream);
                let source = match deadline {
                    Some(deadline) => until(source, deadline),
                    None => source,
                };
                let source = match app.drain_cutoff.clone() {
                    Some(cutoff) => until_cutoff(source, cutoff),
                    None => source,
                };
                AxumBody::from_stream(source)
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

async fn wait_for_cutoff(mut cutoff: tokio::sync::watch::Receiver<bool>) {
    loop {
        if *cutoff.borrow() {
            return;
        }
        if cutoff.changed().await.is_err() {
            pending::<()>().await;
        }
    }
}

fn until_cutoff(
    stream: BoxByteStream,
    cutoff: tokio::sync::watch::Receiver<bool>,
) -> BoxByteStream {
    Box::pin(futures_util::stream::unfold(
        (stream, cutoff),
        |(mut stream, cutoff)| async move {
            tokio::select! {
                biased;
                _ = wait_for_cutoff(cutoff.clone()) => None,
                item = stream.next() => item.map(|item| (item, (stream, cutoff))),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::active_slot::PatchField;
    use crate::overlay::Route;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context as TaskContext, Poll};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    struct NeverStream {
        started: Arc<AtomicBool>,
        dropped: Arc<AtomicBool>,
    }

    impl futures_util::Stream for NeverStream {
        type Item = std::result::Result<bytes::Bytes, StreamError>;

        fn poll_next(
            self: Pin<&mut Self>,
            _context: &mut TaskContext<'_>,
        ) -> Poll<Option<Self::Item>> {
            self.get_mut().started.store(true, Ordering::SeqCst);
            Poll::Pending
        }
    }

    impl Drop for NeverStream {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    fn text(body: &'static str) -> impl Handler<()> {
        move |c: Context<()>, _n: Next<()>| async move { Ok(c.text(body, 200)) }
    }

    #[tokio::test]
    async fn same_stack_two_servers_and_reload_preserves_imperative() {
        let stack = Stack::<()>::new();
        stack.get("/ping", text("pong"));
        let a = Server::new(stack.clone(), (), "127.0.0.1", 0);
        let b = Server::new(stack.clone(), (), "127.0.0.1", 0);
        a.get("/only-a", text("a")).unwrap();
        assert_eq!(a.fetch(Request::new("GET", "/only-a")).await.text(), "a");
        assert_eq!(b.fetch(Request::new("GET", "/only-a")).await.status, 404);
        // Supplied stack unmutated; direct reload has no overlay base.
        assert_eq!(
            stack
                .dispatch(Request::new("GET", "/only-a"), Arc::new(()))
                .await
                .status,
            404
        );
        assert!(matches!(
            a.reload(ServePatch::default()),
            Err(ReloadError::NoOverlayBase)
        ));

        let server = Server::from_options(
            ServeOptions::<()>::new()
                .port(0)
                .route("/ping", text("pong")),
            (),
        );
        server.get("/imperative", text("kept")).unwrap();
        let version = server
            .reload(ServePatch {
                timeout: PatchField::Set(std::time::Duration::from_secs(5)),
                ..ServePatch::default()
            })
            .unwrap();
        assert!(version > 1);
        assert_eq!(
            server
                .fetch(Request::new("GET", "/imperative"))
                .await
                .text(),
            "kept"
        );
        // Set routes replaces whole field, imperative routes included.
        server
            .reload(ServePatch {
                routes: PatchField::Set(vec![(
                    "/ping".to_owned(),
                    Route::Handler(Arc::new(text("pong-2"))),
                )]),
                ..ServePatch::default()
            })
            .unwrap();
        assert_eq!(
            server.fetch(Request::new("GET", "/ping")).await.text(),
            "pong-2"
        );
        assert_eq!(
            server
                .fetch(Request::new("GET", "/imperative"))
                .await
                .status,
            404
        );
    }

    #[tokio::test]
    async fn native_listener_requires_ip_literal_host() {
        let server = Server::new(Stack::<()>::new(), (), "localhost", 0);
        let error = server
            .start_with_shutdown(async {})
            .await
            .expect_err("DNS names must not be resolved by the native listener");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("host must be an IP literal"));
    }

    #[tokio::test]
    async fn native_listener_head_only_keeps_explicit_content_length() {
        let stack = Stack::<()>::new();
        stack.on(
            &["HEAD"],
            "/implicit",
            |_context: Context<()>, _next: Next<()>| async move {
                Ok(crate::net::Response::new(200, b"hidden".to_vec()))
            },
        );
        stack.on(
            &["HEAD"],
            "/explicit",
            |_context: Context<()>, _next: Next<()>| async move {
                Ok(crate::net::Response::new(200, b"hidden body!".to_vec())
                    .header("content-length", "12"))
            },
        );
        let server = Arc::new(Server::new(stack, (), "127.0.0.1", 0));
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let running_server = server.clone();
        let task = tokio::spawn(async move {
            running_server
                .start_with_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await
                .unwrap();
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while server.port() == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("listener should bind");

        async fn head(port: u16, path: &str) -> String {
            let mut client = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            client
                .write_all(
                    format!("HEAD {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                        .as_bytes(),
                )
                .await
                .unwrap();
            let mut response = Vec::new();
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                client.read_to_end(&mut response),
            )
            .await
            .expect("HEAD response should close")
            .unwrap();
            String::from_utf8_lossy(&response).into_owned()
        }

        let implicit = head(server.port(), "/implicit").await;
        assert!(implicit.starts_with("HTTP/1.1 200"), "{implicit}");
        assert!(
            !implicit
                .to_ascii_lowercase()
                .contains("\r\ncontent-length:")
        );
        assert!(implicit.ends_with("\r\n\r\n"), "{implicit}");

        let explicit = head(server.port(), "/explicit").await;
        assert!(explicit.starts_with("HTTP/1.1 200"), "{explicit}");
        assert!(
            explicit
                .to_ascii_lowercase()
                .contains("\r\ncontent-length: 12\r\n"),
            "{explicit}"
        );
        assert!(explicit.ends_with("\r\n\r\n"), "{explicit}");

        shutdown_tx.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .expect("server should stop")
            .unwrap();
    }

    #[tokio::test]
    async fn drain_timeout_cancels_never_ending_response_stream() {
        let started = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        let handler_started = started.clone();
        let handler_dropped = dropped.clone();
        let stack = Stack::<()>::new();
        stack.get("/stream", move |_context: Context<()>, _next: Next<()>| {
            let started = handler_started.clone();
            let dropped = handler_dropped.clone();
            async move {
                Ok(crate::net::Response::new(
                    200,
                    Body::stream(Box::pin(NeverStream { started, dropped })),
                ))
            }
        });
        let server = Arc::new(
            Server::new(stack, (), "127.0.0.1", 0)
                .drain_timeout(std::time::Duration::from_millis(50)),
        );
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let running_server = server.clone();
        let task = tokio::spawn(async move {
            running_server
                .start_with_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await
                .unwrap();
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while server.port() == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("listener should bind");

        let mut client = tokio::net::TcpStream::connect(("127.0.0.1", server.port()))
            .await
            .unwrap();
        client
            .write_all(b"GET /stream HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n")
            .await
            .unwrap();
        let mut headers = Vec::new();
        loop {
            let mut byte = [0u8; 1];
            client.read_exact(&mut byte).await.unwrap();
            headers.push(byte[0]);
            if headers.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        assert!(String::from_utf8_lossy(&headers).starts_with("HTTP/1.1 200"));
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while !started.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("response stream should be polled");

        shutdown_tx.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .expect("drain deadline should terminate the server")
            .unwrap();
        assert!(
            dropped.load(Ordering::SeqCst),
            "stream must be dropped at cutoff"
        );
    }
}
