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

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context as TaskContext, Poll};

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
    drain: Arc<DrainSignal>,
}

/// Broadcasts the hard drain deadline to in-flight dispatch and response streams.
struct DrainSignal {
    sender: tokio::sync::watch::Sender<bool>,
}

impl DrainSignal {
    fn new() -> Self {
        let (sender, _) = tokio::sync::watch::channel(false);
        Self { sender }
    }

    fn cancel(&self) {
        self.sender.send_replace(true);
    }

    async fn cancelled(&self) {
        let mut receiver = self.sender.subscribe();
        if *receiver.borrow() {
            return;
        }
        let _ = receiver.changed().await;
    }
}

/// Owns cancellation while the transport has not produced a response yet.
/// If the service future is dropped by a disconnected peer, cooperative
/// handlers observe cancellation through Context::signal_cancelled().
struct DispatchCancellationGuard {
    token: Arc<AtomicBool>,
    armed: bool,
}

impl DispatchCancellationGuard {
    fn new(token: Arc<AtomicBool>) -> Self {
        Self { token, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for DispatchCancellationGuard {
    fn drop(&mut self) {
        if self.armed {
            self.token.store(true, Ordering::SeqCst);
        }
    }
}

/// Keeps the same request cancellation token alive through response
/// streaming. Dropping the HTTP body before EOF abandons the response; this can
/// mean a peer disconnect, server shutdown, or adapter-side teardown.
struct CancelOnDropBody {
    source: BoxByteStream,
    token: Arc<AtomicBool>,
    completed: bool,
}

impl futures_core::Stream for CancelOnDropBody {
    type Item = std::result::Result<bytes::Bytes, StreamError>;

    fn poll_next(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let result = this.source.as_mut().poll_next(cx);
        if matches!(result, Poll::Ready(None)) {
            this.completed = true;
        }
        result
    }
}

impl Drop for CancelOnDropBody {
    fn drop(&mut self) {
        if !self.completed {
            self.token.store(true, Ordering::SeqCst);
        }
    }
}

/// An Axum router serving `stack` with environment `env`.
pub fn router<E: Send + Sync + 'static>(stack: Stack<E>, env: E) -> Router {
    Router::new()
        .fallback(any(dispatch::<E>))
        .with_state(Arc::new(App {
            core: Arc::new(CoreServer::new(stack.snapshot(), None, "127.0.0.1", 0)),
            env: Arc::new(env),
            drain: Arc::new(DrainSignal::new()),
        }))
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
            drain_timeout: std::time::Duration::from_secs(2),
        }
    }

    pub fn from_options(options: ServeOptions<E>, env: E) -> Self {
        let (host, port) = {
            let (host, port) = options.host_port();
            (host.to_owned(), port)
        };
        let stack = options.compile_ref();
        Self {
            core: Arc::new(CoreServer::new(
                stack,
                Some(Arc::new(options)),
                host,
                port,
            )),
            env: Arc::new(env),
            drain_timeout: std::time::Duration::from_secs(2),
        }
    }

    /// Set the maximum graceful-drain duration after shutdown is signalled.
    /// A zero duration drops the serve future immediately after signalling.
    ///
    /// Unlike the JavaScript `drainTimeoutMs` option (bounded to 60 seconds),
    /// this native Rust builder accepts any `Duration`; callers own that policy.
    pub fn drain_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.drain_timeout = timeout;
        self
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
        self.core.slot.transact(|generation| {
            match &generation.config {
                Some(config) => {
                    let mut next = config.as_ref().clone();
                    next.imperative_route(method.clone(), path.clone(), handler.clone());
                    Ok((next.compile_ref(), Some(Arc::new(next))))
                }
                None => {
                    let builder = generation.stack.snapshot();
                    builder
                        .try_add(&method, &path, handler.clone())
                        .map_err(|error| ReloadError::Invalid(error.to_string()))?;
                    Ok((builder.snapshot(), None))
                }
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
        self.core.slot.transact(|generation| match &generation.config {
            Some(config) => {
                let mut next = config.as_ref().clone();
                next.register_middleware(middleware.clone());
                Ok((next.compile_ref(), Some(Arc::new(next))))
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
            Ok((next.compile_ref(), Some(Arc::new(next))))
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
        // Snapshot and reserve Binding under one lifecycle lock. A
        // reload cannot update the configured address between these
        // operations and leave this bind using a stale host/port.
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
            guard.state = LifecycleState::Binding;
            guard.clone()
        };
        let listener =
            match tokio::net::TcpListener::bind((snapshot.host.as_str(), snapshot.configured_port))
                .await
            {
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
        let (stopping_tx, stopping_rx) = tokio::sync::oneshot::channel();
        let shutdown = async move {
            shutdown.await;
            let mut guard = core
                .lifecycle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.state == LifecycleState::Listening {
                guard.state = LifecycleState::Stopping;
            }
            let _ = stopping_tx.send(());
        };
        let drain = Arc::new(DrainSignal::new());
        let app = Router::new()
            .fallback(any(dispatch::<E>))
            .with_state(Arc::new(App {
                core: self.core.clone(),
                env: self.env.clone(),
                drain: drain.clone(),
            }));
        // Scope the serve future so it is dropped before lifecycle
        // returns to Idle. Otherwise a concurrent start could observe
        // Idle while the old listener future still owns the socket.
        let drain_timeout = self.drain_timeout;
        let result = {
            let serve = axum::serve(listener, app).with_graceful_shutdown(shutdown).into_future();
            tokio::pin!(serve);
            // After the configured graceful-drain bound, dropping the
            // serve future closes remaining connections rather than hanging stop.
            let drain_deadline = async move {
                let _ = stopping_rx.await;
                tokio::time::sleep(drain_timeout).await;
                drain.cancel();
            };
            tokio::select! {
                result = &mut serve => result,
                _ = drain_deadline => Ok(()),
            }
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
    // One token spans handler dispatch and response streaming. The guard
    // covers disconnect-before-response; the body wrapper covers disconnect
    // after headers have been sent.
    let cancellation = Arc::new(AtomicBool::new(false));
    let mut cancellation_guard = DispatchCancellationGuard::new(cancellation.clone());
    let lease = app.core.slot.load();
    let stack = lease.generation().stack.clone();
    let deadline = stack
        .timeout_duration()
        .map(|timeout| tokio::time::Instant::now() + timeout);
    let dispatch = async {
        match deadline {
            Some(deadline) => {
                stack
                    .dispatch_with_timer_and_signal(
                        net_request,
                        app.env.clone(),
                        tokio::time::sleep_until(deadline),
                        cancellation.clone(),
                    )
                    .await
            }
            None => {
                stack
                    .dispatch_signal(net_request, app.env.clone(), cancellation.clone())
                    .await
            }
        }
    };
    let response = tokio::select! {
        response = dispatch => response,
        _ = app.drain.cancelled() => {
            cancellation.store(true, Ordering::SeqCst);
            return error(StatusCode::SERVICE_UNAVAILABLE);
        }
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
            // This is an adapter response-construction failure, not a peer
            // disconnect; do not report it as request cancellation.
            cancellation_guard.disarm();
            return error(StatusCode::INTERNAL_SERVER_ERROR);
        };
        builder = builder.header(name, value);
    }
    if head && status != StatusCode::NO_CONTENT && status != StatusCode::NOT_MODIFIED
        && let Some(length) = head_content_length(declared_length, response.head_content_length)
    {
        builder = builder.header(axum::http::header::CONTENT_LENGTH, length.to_string());
    }
    // The response body is written as it is produced.
    let body = match response.body {
        Body::Buffered(bytes) => {
            cancellation_guard.disarm();
            AxumBody::from(bytes)
        }
        Body::Stream(stream) => {
            cancellation_guard.disarm();
            let source = stream.take().unwrap_or_else(crate::body::empty_stream);
            let source = Box::pin(CancelOnDropBody {
                source,
                token: cancellation.clone(),
                completed: false,
            }) as BoxByteStream;
            let source = until_drain(source, app.drain.clone(), cancellation.clone());
            match deadline {
                Some(deadline) => AxumBody::from_stream(until(source, deadline, cancellation.clone())),
                None => AxumBody::from_stream(source),
            }
        }
    };
    builder
        .body(body)
        .unwrap_or_else(|_| error(StatusCode::INTERNAL_SERVER_ERROR))
}

/// A HEAD response may advertise a length only when the GET
/// representation length is known; unknown is not the same as zero.
fn head_content_length(explicit: Option<usize>, computed: Option<usize>) -> Option<usize> {
    explicit.or(computed)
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
fn until_drain(
    stream: BoxByteStream,
    drain: Arc<DrainSignal>,
    cancellation: Arc<AtomicBool>,
) -> BoxByteStream {
    Box::pin(futures_util::stream::unfold(
        (stream, false),
        move |(mut stream, stopped)| {
            let drain = drain.clone();
            let cancellation = cancellation.clone();
            async move {
                if stopped {
                    return None;
                }
                tokio::select! {
                    _ = drain.cancelled() => {
                        cancellation.store(true, Ordering::SeqCst);
                        Some((
                            Err(StreamError::new("server drain deadline exceeded")),
                            (stream, true),
                        ))
                    }
                    next = stream.next() => next.map(|chunk| (chunk, (stream, false))),
                }
            }
        },
    ))
}

fn until(
    stream: BoxByteStream,
    deadline: tokio::time::Instant,
    cancellation: Arc<AtomicBool>,
) -> BoxByteStream {
    let stream = stream;
    Box::pin(futures_util::stream::unfold(
        (stream, false),
        move |(mut stream, stopped)| {
            let cancellation = cancellation.clone();
            async move {
                if stopped {
                    return None;
                }
                let next = tokio::time::timeout_at(deadline, stream.next()).await;
                match next {
                    Ok(Some(chunk)) => Some((chunk, (stream, false))),
                    Ok(None) => None,
                    Err(_) => {
                        cancellation.store(true, Ordering::SeqCst);
                        Some((
                            Err(StreamError::new(
                                "response stream exceeded the handler timeout",
                            )),
                            (stream, true),
                        ))
                    }
                }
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

    fn text(body: &'static str) -> impl Handler<()> {
        move |c: Context<()>, _n: Next<()>| async move { Ok(c.text(body, 200)) }
    }

    #[test]
    fn head_length_does_not_invent_zero_for_unknown_streams() {
        assert_eq!(head_content_length(None, None), None);
        assert_eq!(head_content_length(Some(0), None), Some(0));
        assert_eq!(head_content_length(None, Some(12)), Some(12));
        assert_eq!(head_content_length(Some(8), Some(12)), Some(8));
    }

    #[test]
    fn native_server_drain_timeout_can_be_overridden() {
        let server = Server::new(Stack::<()>::new(), (), "127.0.0.1", 0);
        assert_eq!(server.drain_timeout, std::time::Duration::from_secs(2));
        let server = server.drain_timeout(std::time::Duration::from_millis(75));
        assert_eq!(server.drain_timeout, std::time::Duration::from_millis(75));
        let server = server.drain_timeout(std::time::Duration::ZERO);
        assert_eq!(server.drain_timeout, std::time::Duration::ZERO);
    }

    #[test]
    fn dropping_dispatch_future_marks_request_cancelled() {
        let token = Arc::new(AtomicBool::new(false));
        {
            let _guard = DispatchCancellationGuard::new(token.clone());
        }
        assert!(token.load(Ordering::SeqCst));
    }

    #[test]
    fn completed_dispatch_does_not_mark_request_cancelled() {
        let token = Arc::new(AtomicBool::new(false));
        let mut guard = DispatchCancellationGuard::new(token.clone());
        guard.disarm();
        drop(guard);
        assert!(!token.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn dropping_streamed_response_marks_request_cancelled() {
        let token = Arc::new(AtomicBool::new(false));
        let source: BoxByteStream = Box::pin(futures_util::stream::pending());
        let body = CancelOnDropBody {
            source,
            token: token.clone(),
            completed: false,
        };
        drop(body);
        assert!(token.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn fully_consumed_response_stream_is_not_cancelled() {
        let token = Arc::new(AtomicBool::new(false));
        let source: BoxByteStream = Box::pin(futures_util::stream::iter(vec![Ok(
            bytes::Bytes::from_static(b"done"),
        )]));
        let mut body = CancelOnDropBody {
            source,
            token: token.clone(),
            completed: false,
        };
        assert_eq!(body.next().await.unwrap().unwrap(), bytes::Bytes::from_static(b"done"));
        assert!(body.next().await.is_none());
        drop(body);
        assert!(!token.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn response_stream_timeout_cancels_context() {
        let token = Arc::new(AtomicBool::new(false));
        let source: BoxByteStream = Box::pin(futures_util::stream::pending());
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(10);
        let mut stream = until(source, deadline, token.clone());

        assert!(stream.next().await.unwrap().is_err());
        assert!(
            token.load(Ordering::SeqCst),
            "a response stream timeout must cancel the request context"
        );
    }

    fn test_request() -> AxumRequest {
        AxumRequest::builder()
            .uri("/test")
            .body(AxumBody::empty())
            .unwrap()
    }

    #[tokio::test]
    async fn drain_deadline_cancels_pending_native_handler() {
        let captured = Arc::new(std::sync::Mutex::new(None));
        let captured_handler = captured.clone();
        let started = Arc::new(tokio::sync::Notify::new());
        let started_handler = started.clone();
        let stack = Stack::new();
        stack.get("/test", move |c: Context<()>, _next: Next<()>| {
            let captured = captured_handler.clone();
            let started = started_handler.clone();
            async move {
                *captured.lock().unwrap() = Some(c);
                started.notify_one();
                std::future::pending::<crate::net::Result<crate::net::Response>>().await
            }
        });
        let app = Arc::new(App {
            core: Arc::new(CoreServer::new(stack.snapshot(), None, "127.0.0.1", 0)),
            env: Arc::new(()),
            drain: Arc::new(DrainSignal::new()),
        });
        let task = tokio::spawn(dispatch(State(app.clone()), test_request()));
        started.notified().await;
        app.drain.cancel();

        let response = task.await.unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            captured.lock().unwrap().as_ref().unwrap().signal_cancelled(),
            "the drain deadline must cancel the active request context"
        );
    }

    #[tokio::test]
    async fn disconnect_while_handler_is_pending_cancels_context() {
        let captured_slot = Arc::new(std::sync::Mutex::new(None));
        let slot = captured_slot.clone();
        let started = Arc::new(tokio::sync::Notify::new());
        let started_handler = started.clone();
        let stack = Stack::new();
        stack.get("/test", move |c: Context<()>, _next: Next<()>| {
            let slot = slot.clone();
            let started = started_handler.clone();
            async move {
                *slot.lock().unwrap() = Some(c.clone());
                started.notify_one();
                std::future::pending::<crate::net::Result<crate::net::Response>>().await
            }
        });
        let app = Arc::new(App {
            core: Arc::new(CoreServer::new(stack.snapshot(), None, "127.0.0.1", 0)),
            env: Arc::new(()),
            drain: Arc::new(DrainSignal::new()),
        });
        let task = tokio::spawn(async move {
            dispatch(State(app), test_request()).await
        });
        started.notified().await;
        task.abort();
        let _ = task.await;
        assert!(
            captured_slot.lock().unwrap().as_ref().unwrap().signal_cancelled(),
            "dropping the transport dispatch future must cancel its context"
        );
    }

    #[tokio::test]
    async fn real_peer_disconnect_cancels_pending_native_handler() {
        let captured = Arc::new(std::sync::Mutex::new(None));
        let captured_handler = captured.clone();
        let started = Arc::new(tokio::sync::Notify::new());
        let started_handler = started.clone();
        let stack = Stack::new();
        stack.get("/test", move |c: Context<()>, _next: Next<()>| {
            let captured = captured_handler.clone();
            let started = started_handler.clone();
            async move {
                *captured.lock().unwrap() = Some(c);
                started.notify_one();
                std::future::pending::<crate::net::Result<crate::net::Response>>().await
            }
        });
        let server = Arc::new(Server::new(stack, (), "127.0.0.1", 0));
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let running_server = server.clone();
        let running = tokio::spawn(async move {
            running_server
                .start_with_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while server.port() == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("server should bind");
        let mut socket = tokio::net::TcpStream::connect(("127.0.0.1", server.port()))
            .await
            .unwrap();
        use tokio::io::AsyncWriteExt;
        socket
            .write_all(b"GET /test HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), started.notified())
            .await
            .expect("handler should start after the request is sent");
        drop(socket);

        let cancellation_observed = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            async {
                loop {
                    if captured
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|context| context.signal_cancelled())
                    {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            },
        )
        .await
        .is_ok();
        let _ = shutdown_tx.send(());
        let server_result = running.await.unwrap();
        assert!(server_result.is_ok());
        assert!(
            cancellation_observed,
            "a real TCP peer disconnect must cancel the handler before the drain deadline"
        );
    }

    #[tokio::test]
    async fn timeout_cancels_context_before_returning_gateway_timeout() {
        let captured_slot = Arc::new(std::sync::Mutex::new(None));
        let slot = captured_slot.clone();
        let stack = Stack::new().timeout(Some(std::time::Duration::from_millis(10)));
        stack.get("/test", move |c: Context<()>, _next: Next<()>| {
            let slot = slot.clone();
            async move {
                *slot.lock().unwrap() = Some(c);
                std::future::pending::<crate::net::Result<crate::net::Response>>().await
            }
        });
        let app = Arc::new(App {
            core: Arc::new(CoreServer::new(stack.snapshot(), None, "127.0.0.1", 0)),
            env: Arc::new(()),
            drain: Arc::new(DrainSignal::new()),
        });
        let response = dispatch(State(app), test_request()).await;
        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
        assert!(
            captured_slot.lock().unwrap().as_ref().unwrap().signal_cancelled(),
            "the deadline must win by cancelling the request context"
        );
    }

    #[tokio::test]
    async fn dropping_response_body_cancels_context() {
        let captured_slot = Arc::new(std::sync::Mutex::new(None));
        let slot = captured_slot.clone();
        let stack = Stack::new();
        stack.get("/test", move |c: Context<()>, _next: Next<()>| {
            let slot = slot.clone();
            async move {
                *slot.lock().unwrap() = Some(c.clone());
                let source: BoxByteStream = Box::pin(futures_util::stream::pending());
                Ok(c.stream(source, "text/plain"))
            }
        });
        let app = Arc::new(App {
            core: Arc::new(CoreServer::new(stack.snapshot(), None, "127.0.0.1", 0)),
            env: Arc::new(()),
            drain: Arc::new(DrainSignal::new()),
        });
        let response = dispatch(State(app), test_request()).await;
        drop(response.into_body());
        assert!(
            captured_slot.lock().unwrap().as_ref().unwrap().signal_cancelled(),
            "dropping a streamed HTTP response must cancel its context"
        );
    }

    #[tokio::test]
    async fn completed_response_body_does_not_cancel_context() {
        let captured_slot = Arc::new(std::sync::Mutex::new(None));
        let slot = captured_slot.clone();
        let stack = Stack::new();
        stack.get("/test", move |c: Context<()>, _next: Next<()>| {
            let slot = slot.clone();
            async move {
                *slot.lock().unwrap() = Some(c.clone());
                let source: BoxByteStream = Box::pin(futures_util::stream::iter(vec![Ok(
                    bytes::Bytes::from_static(b"done"),
                )]));
                Ok(c.stream(source, "text/plain"))
            }
        });
        let app = Arc::new(App {
            core: Arc::new(CoreServer::new(stack.snapshot(), None, "127.0.0.1", 0)),
            env: Arc::new(()),
            drain: Arc::new(DrainSignal::new()),
        });
        let response = dispatch(State(app), test_request()).await;
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(bytes, bytes::Bytes::from_static(b"done"));
        assert!(
            !captured_slot.lock().unwrap().as_ref().unwrap().signal_cancelled(),
            "normal body completion must not be reported as cancellation"
        );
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
            stack.dispatch(Request::new("GET", "/only-a"), Arc::new(())).await.status,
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
            server.fetch(Request::new("GET", "/imperative")).await.text(),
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
        assert_eq!(server.fetch(Request::new("GET", "/ping")).await.text(), "pong-2");
        assert_eq!(
            server.fetch(Request::new("GET", "/imperative")).await.status,
            404
        );
    }
}
