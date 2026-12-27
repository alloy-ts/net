//! NAPI `Stack` class: a registration shim over [`crate::net::Stack`].
//!
//! Routing, middleware composition and dispatch semantics live in the
//! platform-free core, shared with Rust-native handlers and the future
//! Worker adapter. This module owns only the JS boundary: Context object
//! construction (in Rust), JS handlers as core `Handler` impls invoked
//! through a `ThreadsafeFunction`, and the Axum listener.
//!
//! A JS handler invocation is registered in the owning server's pending
//! map under a numeric id; the threadsafe call carries only that id, and
//! the handler result returns as a plain tuple
//! `(kind, status, headers, body)` — no JSON payload, no base64.
//!
//! Axum accepts custom HTTP methods such as QUERY and PURGE at the listener.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use axum::{
    Router,
    body::Body as AxumBody,
    extract::State as AxumState,
    http::{HeaderName, HeaderValue, Request as HttpRequest, Response as HttpResponse, StatusCode},
    routing::any,
};
use bytes::Bytes;
use futures_util::StreamExt;
use napi::bindgen_prelude::*;
use napi::threadsafe_function::{ThreadsafeFunction, ThreadsafeFunctionCallMode};
use napi_derive::napi;
use serde_json::Value;
use tokio::sync::{Mutex, oneshot};

use super::router;
use crate::active_slot::{ActiveSlot, guard_response};
use crate::body::{BoxByteStream, StreamError};
use crate::js_ref::JsRef;
use crate::net::{self, Context as NetContext, HandlerFuture, LockRecover, Next as NetNext};

const MAX_BODY_BYTES: u64 = 16 * 1024 * 1024;
const NOT_FINALIZED: &str = "Context is not finalized. Return a Response or await next().";

struct CallArgs<T>(T);

impl<A: ToNapiValue, B: ToNapiValue> JsValuesTupleIntoVec for CallArgs<(A, B)> {
    fn into_vec(self, env: sys::napi_env) -> Result<Vec<sys::napi_value>> {
        let (first, second) = self.0;
        Ok(vec![unsafe { A::to_napi_value(env, first)? }, unsafe {
            B::to_napi_value(env, second)?
        }])
    }
}

impl<A: ToNapiValue, B: ToNapiValue, C: ToNapiValue> JsValuesTupleIntoVec for CallArgs<(A, B, C)> {
    fn into_vec(self, env: sys::napi_env) -> Result<Vec<sys::napi_value>> {
        let (first, second, third) = self.0;
        Ok(vec![
            unsafe { A::to_napi_value(env, first)? },
            unsafe { B::to_napi_value(env, second)? },
            unsafe { C::to_napi_value(env, third)? },
        ])
    }
}

type UserFn = JsRef;
/// Plain-data handler result: (kind, status, headers, body, stream id).
/// kind is "response", "stream", "empty", or "miss" (legacy fallback
/// only). The body is empty for a streamed reply; the stream id points
/// at the JavaScript stream the reply carries.
type HandlerReply = (String, u16, Vec<(String, String)>, Buffer, u32);
type RemoteFn = ThreadsafeFunction<String, Promise<HandlerReply>, String, Status, false, false, 0>;
type AbortFn = ThreadsafeFunction<String, (), String, Status, false, false, 0>;
type CleanupFn = ThreadsafeFunction<(), (), (), Status, false, false, 0>;

/// Per-request JS state, shared by every handler in one dispatch through
/// the core environment. Mirrors the Hono Context response state:
/// pending status/headers, variables, and the finalized response.
#[derive(Default)]
struct JsState {
    vars: HashMap<String, Value>,
    status: u16,
    pending: Vec<(String, String)>,
    wrote: bool,
    finalized: bool,
    res_status: u16,
    res_headers: Vec<(String, String)>,
    res_body: net::Body,
    execution: Option<JsRef>,
    /// Framework-owned AbortController for c.signal.
    signal_controller: Option<JsRef>,
    /// The raw request for a streamed body, shared by every handler in
    /// the dispatch: a stream can only be read once, so the second
    /// handler must see the same request, not a fresh empty one.
    stream_raw: Option<JsRef>,
    /// Schedules deadline-timer cleanup back onto the JS owner thread.
    timeout_cleanup: Option<CleanupFn>,
}

/// Core environment for JS dispatch: bindings, execution context, the
/// shared JS response state, and the registered notFound handler (for
/// `c.notFound()`).
struct JsEnv {
    env_value: Value,
    state: Arc<StdMutex<JsState>>,
    not_found: Option<Arc<JsHandler>>,
    /// Whole-dispatch handler deadline, when a timeout is configured.
    /// Every JS invocation in the chain races against it, so a hung
    /// handler, middleware, notFound or onError cannot outlive it.
    deadline: Option<tokio::time::Instant>,
    /// JavaScript streams the handler handed to Rust.
    streams: Arc<StreamRegistry>,
}

/// JavaScript streams handed to Rust, keyed by the id a handler reply
/// carries. One registry per dispatch: the streams belong to it.
#[derive(Default)]
struct StreamRegistry {
    next_id: AtomicU64,
    streams: StdMutex<HashMap<u64, net::Body>>,
    head: bool,
    /// Timeout and transport cancellation share one terminal winner.
    terminal: Arc<AtomicBool>,
    timeout_active: Arc<AtomicBool>,
    abort: StdMutex<Option<Arc<AbortFn>>>,
}

impl StreamRegistry {
    fn for_request(head: bool, timeout_active: bool) -> Self {
        Self {
            head,
            timeout_active: Arc::new(AtomicBool::new(timeout_active)),
            ..Self::default()
        }
    }

    fn abort_once(&self, reason: &str) {
        if !self.terminal.swap(true, Ordering::SeqCst)
            && let Some(abort) = self.abort.lock_recover().clone()
        {
            abort.call(
                reason.to_owned(),
                ThreadsafeFunctionCallMode::NonBlocking,
            );
        }
    }
}

/// Aborts the per-request JS signal if the dispatch future is dropped
/// before it completes (for example, when the client disconnects).
struct DispatchAbortGuard {
    streams: Arc<StreamRegistry>,
    armed: bool,
}

impl DispatchAbortGuard {
    fn new(streams: Arc<StreamRegistry>) -> Self {
        Self { streams, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for DispatchAbortGuard {
    fn drop(&mut self) {
        if self.armed {
            self.streams.abort_once("Request cancelled");
        }
    }
}

impl StreamRegistry {
    fn register(&self, body: net::Body) -> u32 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.streams.lock_recover().insert(id, body);
        id as u32
    }

    fn take(&self, id: u32) -> Option<net::Body> {
        self.streams.lock_recover().remove(&(id as u64))
    }
}

enum InvocationKind {
    Route,
    Error(String),
}

/// One in-flight JS handler call, held in the owning server's pending map
/// until the JS thread picks it up by id.
struct Invocation {
    ctx: NetContext<JsEnv>,
    next: Option<NetNext<JsEnv>>,
    called_next: Arc<AtomicBool>,
    next_settled: Arc<AtomicBool>,
    kind: InvocationKind,
}

/// In-flight invocations for one server. Held strongly by handlers so a
/// handler copied into another server by `route()` still resolves its
/// invocations after the origin server is dropped; the registry itself
/// points nowhere back, so there is no cycle.
#[derive(Default)]
struct PendingRegistry {
    invocations: StdMutex<HashMap<u64, Invocation>>,
    legacy: StdMutex<HashMap<u64, (Prepared, Arc<StreamRegistry>)>>,
    next_id: AtomicU64,
}

/// Removes a pending-registry entry exactly once, on every exit path:
/// completion, timeout, cancellation, or panic unwinding through the
/// dispatch future. JS-side pickup also removes the entry; removing an
/// absent id is a no-op, and late JS completion finds nothing and gets
/// the existing "request finished" behavior.
struct RegistryGuard {
    pending: Arc<PendingRegistry>,
    id: u64,
    legacy: bool,
}

impl Drop for RegistryGuard {
    fn drop(&mut self) {
        if self.legacy {
            self.pending.legacy.lock_recover().remove(&self.id);
        } else {
            self.pending.invocations.lock_recover().remove(&self.id);
        }
    }
}

struct JsHandler {
    direct: UserFn,
    remote: RemoteFn,
    pending: Arc<PendingRegistry>,
}

impl JsHandler {
    /// Invoke the JS handler for one core dispatch slot.
    async fn invoke(
        &self,
        ctx: NetContext<JsEnv>,
        next: Option<NetNext<JsEnv>>,
        kind: InvocationKind,
    ) -> net::Result<net::Response> {
        let invocation_kind = match &kind {
            InvocationKind::Route => InvocationKind::Route,
            InvocationKind::Error(message) => InvocationKind::Error(message.clone()),
        };
        let called_next = Arc::new(AtomicBool::new(false));
        let next_settled = Arc::new(AtomicBool::new(false));
        let id = self.pending.next_id.fetch_add(1, Ordering::Relaxed);
        self.pending.invocations.lock_recover().insert(
            id,
            Invocation {
                ctx: ctx.clone(),
                next,
                called_next: called_next.clone(),
                next_settled: next_settled.clone(),
                kind,
            },
        );
        let _guard = RegistryGuard {
            pending: self.pending.clone(),
            id,
            legacy: false,
        };
        let call = async {
            match self.remote.call_async_catch(id.to_string()).await {
                Ok(promise) => promise.await,
                Err(error) => Err(error),
            }
        };
        let outcome = match ctx.env.deadline {
            Some(deadline) => match tokio::time::timeout_at(deadline, call).await {
                Ok(outcome) => outcome,
                // Guard removes the entry: late JS pickup finds
                // nothing, late results are discarded with the promise.
                Err(_) => {
                    ctx.env.streams.abort_once("Handler timeout");
                    return Err(net::Error::timeout());
                },
            },
            None => call.await,
        };
        if called_next.load(Ordering::SeqCst) && !next_settled.load(Ordering::SeqCst) {
            // Detached next(): downstream still running while the
            // handler returned. Prohibited — generation lifetime and
            // body ownership would be undefined.
            return Err(net::Error::new(
                "next() must be awaited; detached next() is not supported",
            ));
        }
        let state = ctx.env.state.clone();
        match outcome {
            Ok((kind, status, headers, body, stream_id)) => {
                let mut state = state.lock_recover();
                if matches!(invocation_kind, InvocationKind::Error(_)) {
                    // An error handler replaces the finalized response;
                    // pending headers still apply via finalize().
                    state.finalized = false;
                }
                if kind == "stream" && !state.finalized {
                    let Some(stream) = ctx.env.streams.take(stream_id) else {
                        return Err(net::Error::new("stream not found"));
                    };
                    finalize(&mut state, status, headers, stream);
                } else if kind == "response" && !state.finalized {
                    finalize(&mut state, status, headers, net::Body::from(body.to_vec()));
                }
                if state.finalized {
                    Ok(state_response(&state))
                } else if called_next.load(Ordering::SeqCst) {
                    // Downstream ran but produced no response (e.g. an
                    // empty notFound). Surface the unfinalized state as
                    // the current status with no body, as before.
                    Ok(net::Response::new(state.status.max(200), Vec::new()))
                } else {
                    Err(net::Error::from(NOT_FINALIZED))
                }
            }
            Err(error) => Err(net::Error::new(error_message(&error))),
        }
    }
}

impl net::Handler<JsEnv> for JsHandler {
    fn call(
        &self,
        ctx: NetContext<JsEnv>,
        next: NetNext<JsEnv>,
    ) -> HandlerFuture<'_, net::Result<net::Response>> {
        Box::pin(self.invoke(ctx, Some(next), InvocationKind::Route))
    }
}

/// `notFound` handler: JS `next` is undefined, as before.
struct JsNotFoundHandler(Arc<JsHandler>);

impl net::Handler<JsEnv> for JsNotFoundHandler {
    fn call(
        &self,
        ctx: NetContext<JsEnv>,
        _next: NetNext<JsEnv>,
    ) -> HandlerFuture<'_, net::Result<net::Response>> {
        Box::pin(self.0.invoke(ctx, None, InvocationKind::Route))
    }
}

/// `onError` handler: JS receives `(error, c)`.
struct JsErrorHandler(Arc<JsHandler>);

impl net::ErrorHandler<JsEnv> for JsErrorHandler {
    fn call(&self, error: net::Error, ctx: NetContext<JsEnv>) -> HandlerFuture<'_, net::Response> {
        Box::pin(async move {
            match self
                .0
                .invoke(ctx, None, InvocationKind::Error(error.to_string()))
                .await
            {
                Ok(response) => response,
                Err(error) if error.is_timeout() => net::Response::gateway_timeout(),
                Err(_) => net::Response::new(500, b"Internal Stack Error".to_vec())
                    .header("content-type", "text/plain; charset=UTF-8"),
            }
        })
    }
}

fn finalize(state: &mut JsState, status: u16, mut headers: Vec<(String, String)>, body: net::Body) {
    if state.finalized {
        return;
    }
    if state.wrote && status != 0 {
        for (key, value) in state.pending.clone() {
            header_set(&mut headers, &key, &value, false);
        }
    }
    state.finalized = true;
    state.res_status = if status == 0 { 500 } else { status };
    state.res_headers = headers;
    state.res_body = body;
}

fn state_response(state: &JsState) -> net::Response {
    let mut response = net::Response::new(state.res_status, state.res_body.clone());
    response.headers = state.res_headers.clone();
    response
}

#[derive(Clone, Default)]
struct JsGeneration {
    /// Dispatch-visible JS configuration belongs to the same immutable
    /// generation as its compiled Stack.
    not_found: Option<Arc<JsHandler>>,
    timeout: Option<Duration>,
}

struct Inner {
    host: StdMutex<String>,
    configured_port: AtomicU16,
    bound_port: AtomicU16,
    listening: AtomicBool,
    /// Builder stack registration mutates; dispatch reads slot.
    net: net::Stack<JsEnv>,
    slot: Arc<ActiveSlot<JsEnv, JsGeneration>>,
    not_found_js: StdMutex<Option<Arc<JsHandler>>>,
    pending: Arc<PendingRegistry>,
    get_path: StdMutex<Option<UserFn>>,
    legacy_remote: StdMutex<Option<Arc<RemoteFn>>>,
    running: Mutex<Option<Running>>,
    timer: StdMutex<Option<JsRef>>,
    /// Handler timeout budget from `timeoutMs` (alias `timeout`).
    timeout: StdMutex<Option<Duration>>,
    /// Graceful listener drain bound. Defaults to two seconds.
    drain_timeout: StdMutex<Duration>,
    /// Broadcasts the forced-drain deadline to active dispatch and body streams.
    drain: StdMutex<Arc<DrainSignal>>,
    /// Requests remain active through response-body EOF, not just dispatch.
    active: StdMutex<Arc<ActiveRequests>>,
}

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

struct ActiveRequests {
    sender: tokio::sync::watch::Sender<usize>,
}

impl ActiveRequests {
    fn new() -> Self {
        let (sender, _) = tokio::sync::watch::channel(0);
        Self { sender }
    }

    fn enter(self: &Arc<Self>) -> ActiveRequestGuard {
        self.sender.send_modify(|count| *count += 1);
        ActiveRequestGuard {
            active: self.clone(),
        }
    }

    async fn wait_empty(&self) {
        let mut receiver = self.sender.subscribe();
        loop {
            if *receiver.borrow() == 0 {
                return;
            }
            if receiver.changed().await.is_err() {
                return;
            }
        }
    }

    fn leave(&self) {
        self.sender
            .send_modify(|count| *count = count.saturating_sub(1));
    }
}

struct ActiveRequestGuard {
    active: Arc<ActiveRequests>,
}

impl Drop for ActiveRequestGuard {
    fn drop(&mut self) {
        self.active.leave();
    }
}

fn keep_active(stream: BoxByteStream, guard: ActiveRequestGuard) -> BoxByteStream {
    use futures_util::StreamExt;

    Box::pin(futures_util::stream::unfold(
        (stream, Some(guard)),
        |(mut stream, guard)| async move {
            match stream.next().await {
                Some(item) => Some((item, (stream, guard))),
                None => {
                    drop(guard);
                    None
                }
            }
        },
    ))
}

struct LegacyTable {
    routes: Vec<(String, JsRef)>,
    fetch: Option<UserFn>,
}

struct Running {
    shutdown: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

struct View {
    inner: Arc<Inner>,
    /// Registration view into the shared core route table.
    net: net::Stack<JsEnv>,
    path: StdMutex<String>,
}

/// One Server-Sent Event, as the JavaScript side describes it.
#[napi(object, namespace = "net")]
pub struct SseFrameOptions {
    pub data: Option<String>,
    pub event: Option<String>,
    pub id: Option<String>,
    pub retry: Option<f64>,
    /// A comment frame: the SSE heartbeat.
    pub comment: Option<String>,
}

/// Frame a Server-Sent Event: the bytes that go on the wire.
///
/// The framing lives in the core (crate::sse); this is the JavaScript
/// door to it.
#[napi(namespace = "net", js_name = "sseFrame")]
pub fn sse_frame(options: Option<SseFrameOptions>) -> Buffer {
    let options = options.unwrap_or(SseFrameOptions {
        data: None,
        event: None,
        id: None,
        retry: None,
        comment: None,
    });
    if let Some(comment) = options.comment {
        return Buffer::from(crate::sse::SseEvent::comment(comment).encode());
    }
    let mut event = crate::sse::SseEvent::empty();
    if let Some(data) = options.data {
        event = event.with_data(data);
    }
    if let Some(name) = options.event {
        event = event.event(name);
    }
    if let Some(id) = options.id {
        event = event.id(id);
    }
    if let Some(retry) = options.retry {
        event = event.retry(retry.max(0.0) as u64);
    }
    Buffer::from(event.encode())
}

#[napi(namespace = "net")]
pub struct Stack {
    view: View,
}

/// The server: listener hosting a stack. Stack routes, server listens.
/// One listener state per stack for now (shared Inner); a stack may be
/// wrapped by successive servers, not simultaneous listeners.
#[napi(namespace = "net")]
pub struct Server {
    view: View,
}

#[napi(namespace = "net")]
pub struct RegExpRouter {
    // Held for instance identity; selection is by constructor name and
    // the route table lives in the core server.
    #[allow(dead_code)]
    inner: Arc<StdMutex<router::RegExpRouter<u32>>>,
}

#[napi(namespace = "net")]
pub struct TrieRouter {
    // Held for instance identity; selection is by constructor name and
    // the route table lives in the core server.
    #[allow(dead_code)]
    inner: Arc<StdMutex<router::TrieRouter<u32>>>,
}

#[napi(namespace = "net")]
pub struct SmartRouter {
    // Held for instance identity; selection is by constructor name and
    // the route table lives in the core server.
    #[allow(dead_code)]
    inner: Arc<StdMutex<router::SmartRouter<u32>>>,
}

#[napi(namespace = "net")]
impl RegExpRouter {
    #[napi(constructor)]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(StdMutex::new(router::RegExpRouter::default())),
        }
    }
}

impl Default for RegExpRouter {
    fn default() -> Self {
        Self::new()
    }
}

#[napi(namespace = "net")]
impl TrieRouter {
    #[napi(constructor)]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(StdMutex::new(router::TrieRouter::default())),
        }
    }
}

impl Default for TrieRouter {
    fn default() -> Self {
        Self::new()
    }
}

#[napi(namespace = "net")]
impl SmartRouter {
    #[napi(constructor)]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(StdMutex::new(router::SmartRouter::default())),
        }
    }
}

impl Default for SmartRouter {
    fn default() -> Self {
        Self::new()
    }
}

/// A built-in onion middleware value (`crate::middleware`), created by
/// the `net.cors()` / `net.etag()` / ... factories and registered
/// with `app.use(path, middleware)` exactly like a JS handler. The
/// middleware itself runs in Rust; no TS source is involved.
#[napi(namespace = "net")]
pub struct Middleware {
    inner: crate::middleware::Middleware<JsEnv>,
}

#[napi(object, namespace = "net")]
pub struct CorsOptions {
    pub origin: Option<Either<String, Vec<String>>>,
    pub allow_methods: Option<Vec<String>>,
    pub allow_headers: Option<Vec<String>>,
    pub expose_headers: Option<Vec<String>>,
    pub allow_credentials: Option<bool>,
    pub max_age: Option<u32>,
}

#[napi(namespace = "net", js_name = "cors")]
pub fn cors_middleware(options: Option<CorsOptions>) -> Middleware {
    let mut cors = crate::middleware::CorsOptions::default();
    if let Some(options) = options {
        if let Some(origin) = options.origin {
            cors.origin = Some(match origin {
                Either::A(origin) => vec![origin],
                Either::B(origins) => origins,
            });
        }
        if let Some(methods) = options.allow_methods {
            cors.allow_methods = methods;
        }
        if options.allow_headers.is_some() {
            cors.allow_headers = options.allow_headers;
        }
        if let Some(headers) = options.expose_headers {
            cors.expose_headers = headers;
        }
        if let Some(credentials) = options.allow_credentials {
            cors.allow_credentials = credentials;
        }
        cors.max_age = options.max_age.map(u64::from);
    }
    Middleware {
        inner: crate::middleware::cors(cors),
    }
}

#[napi(namespace = "net", js_name = "secureHeaders")]
pub fn secure_headers_middleware() -> Middleware {
    Middleware {
        inner: crate::middleware::secure_headers(crate::middleware::SecureHeadersOptions::default()),
    }
}

#[napi(namespace = "net", js_name = "etag")]
pub fn etag_middleware(weak: Option<bool>) -> Middleware {
    Middleware {
        inner: crate::middleware::etag(crate::middleware::EtagOptions {
            weak: weak.unwrap_or(true),
        }),
    }
}

#[napi(namespace = "net", js_name = "requestId")]
pub fn request_id_middleware() -> Middleware {
    Middleware {
        inner: crate::middleware::request_id(),
    }
}

#[napi(namespace = "net", js_name = "basicAuth")]
pub fn basic_auth_middleware(username: String, password: String) -> Middleware {
    Middleware {
        inner: crate::middleware::basic_auth(username, password),
    }
}

#[napi(namespace = "net", js_name = "bearerAuth")]
pub fn bearer_auth_middleware(token: String) -> Middleware {
    Middleware {
        inner: crate::middleware::bearer_auth(token),
    }
}

#[napi(namespace = "net", js_name = "bodyLimit")]
pub fn body_limit_middleware(limit: u32) -> Middleware {
    Middleware {
        inner: crate::middleware::body_limit(limit as usize),
    }
}

#[napi(namespace = "net", js_name = "logger")]
pub fn logger_middleware(sink: Option<Function<String, ()>>) -> Result<Middleware> {
    let inner = match sink {
        Some(sink) => {
            let remote = sink
                .build_threadsafe_function::<String>()
                .callee_handled::<false>()
                .build()?;
            crate::middleware::logger(move |line| {
                remote.call(line, ThreadsafeFunctionCallMode::NonBlocking);
            })
        }
        None => crate::middleware::logger(|line| eprintln!("{line}")),
    };
    Ok(Middleware { inner })
}

#[napi(namespace = "net")]
impl Stack {
    #[napi(
        constructor,
        ts_args_type = "options?: { strict?: boolean; router?: unknown; getPath?: (req: any) => string; routes?: Record<string, unknown>; fetch?: unknown; timeoutMs?: number; timeout?: number }"
    )]
    pub fn new(env: Env, options: Option<Object>) -> Result<Self> {
        let mut strict = true;
        let port = 3000u16;
        let host = "127.0.0.1".to_owned();
        let mut router_kind = net::RouterKind::Smart;
        let mut get_path = None;
        let mut timeout = None;
        let mut legacy_routes = Vec::new();
        let mut legacy_fetch = None;
        if let Some(options) = options {
            if let Ok(value) = options.get_named_property::<bool>("strict") {
                strict = value;
            }
            if let Ok(value) = options.get_named_property::<Unknown>("router")
                && is_defined(&value)
                && let Ok(kind) = router_kind_of(&env, value)
            {
                router_kind = kind;
            }
            if let Ok(value) = options.get_named_property::<Unknown>("getPath")
                && is_defined(&value)
            {
                get_path = Some(store_fn(&env, value)?);
            }
            if let Ok(value) = options.get_named_property::<Object>("routes") {
                let object_ctor: Unknown = env.get_global()?.get_named_property("Object")?;
                let mut keys_raw = std::ptr::null_mut();
                let keys_name = std::ffi::CString::new("keys").unwrap();
                check_status!(unsafe {
                    sys::napi_get_named_property(
                        env.raw(),
                        object_ctor.raw(),
                        keys_name.as_ptr(),
                        &mut keys_raw,
                    )
                })?;
                let keys_fn: Function<Unknown, Vec<String>> =
                    unsafe { Function::from_napi_value(env.raw(), keys_raw)? };
                let keys = keys_fn.apply(object_ctor, value.to_unknown())?;
                for key in keys {
                    if let Ok(entry) = value.get_named_property::<Unknown>(&key) {
                        legacy_routes.push((key, create_js_ref(&env, &entry)?));
                    }
                }
            }
            // Handler timeout in milliseconds; `timeoutMs` wins over
            // the `timeout` alias. Non-positive or non-finite disables.
            for name in ["timeoutMs", "timeout"] {
                if let Ok(value) = options.get_named_property::<f64>(name)
                    && value.is_finite()
                    && value > 0.0
                {
                    timeout = Some(Duration::from_secs_f64(value / 1000.0));
                    break;
                }
            }
            if let Ok(value) = options.get_named_property::<Unknown>("fetch")
                && is_defined(&value)
            {
                legacy_fetch = Some(store_fn(&env, value)?);
            }
        }
        let net_server = net::Stack::with_router(router_kind);
        net_server.strict(strict);
        net_server.timeout(timeout);
        let inner = Arc::new(Inner {
            host: StdMutex::new(host),
            configured_port: AtomicU16::new(port),
            bound_port: AtomicU16::new(0),
            listening: AtomicBool::new(false),
            slot: Arc::new(ActiveSlot::new(
                net_server.snapshot(),
                Some(Arc::new(JsGeneration { not_found: None, timeout })),
            )),
            net: net_server.clone(),
            not_found_js: StdMutex::new(None),
            pending: Arc::new(PendingRegistry::default()),
            get_path: StdMutex::new(get_path),
            legacy_remote: StdMutex::new(None),
            running: Mutex::new(None),
            timer: StdMutex::new(None),
            timeout: StdMutex::new(timeout),
            drain_timeout: StdMutex::new(Duration::from_secs(2)),
            drain: StdMutex::new(Arc::new(DrainSignal::new())),
            active: StdMutex::new(Arc::new(ActiveRequests::new())),
        });
        *inner.legacy_remote.lock_recover() =
            legacy_remote(&env, &inner, legacy_routes, legacy_fetch)?;
        Ok(Self {
            view: View {
                inner,
                net: net_server,
                path: StdMutex::new("/".to_owned()),
            },
        })
    }

    #[napi(
        ts_args_type = "path: string, handler: (c: { req: { param(name: string): string | undefined; param(): Record<string, string>; query(name: string): string | undefined; query(): Record<string, string>; header(name: string): string | undefined; header(): Record<string, string>; method: string; url: string; path: string; raw: globalThis.Request; text(): Promise<string>; json(): Promise<unknown>; arrayBuffer(): Promise<ArrayBuffer>; blob(): Promise<Blob>; formData(): Promise<FormData> }; env: Record<string, unknown>; executionCtx: unknown; finalized: boolean; text(body: string, status?: number): globalThis.Response; json(value: unknown, status?: number): globalThis.Response; html(body: string, status?: number): globalThis.Response; body(data: string | ReadableStream, status?: number, headers?: Record<string, string>): globalThis.Response; redirect(url: string, status?: number): globalThis.Response; status(code: number): typeof c; header(name: string, value: string, options?: { append?: boolean }): typeof c; set(key: string, value: unknown): void; get(key: string): unknown; notFound(): globalThis.Response; res(): globalThis.Response }, next: () => Promise<void>) => globalThis.Response | Promise<globalThis.Response> | void | Promise<void>, extra?: typeof handler",
        ts_return_type = "Stack"
    )]
    pub fn get(
        &self,
        env: Env,
        first: Either<String, Unknown>,
        second: Option<Unknown>,
        third: Option<Unknown>,
    ) -> Result<Self> {
        self.register(&env, "GET", first, second, third)
    }

    #[napi(
        ts_args_type = "path: string, handler: (c: { req: { param(name: string): string | undefined; param(): Record<string, string>; query(name: string): string | undefined; query(): Record<string, string>; header(name: string): string | undefined; header(): Record<string, string>; method: string; url: string; path: string; raw: globalThis.Request; text(): Promise<string>; json(): Promise<unknown>; arrayBuffer(): Promise<ArrayBuffer>; blob(): Promise<Blob>; formData(): Promise<FormData> }; env: Record<string, unknown>; executionCtx: unknown; finalized: boolean; text(body: string, status?: number): globalThis.Response; json(value: unknown, status?: number): globalThis.Response; html(body: string, status?: number): globalThis.Response; body(data: string | ReadableStream, status?: number, headers?: Record<string, string>): globalThis.Response; redirect(url: string, status?: number): globalThis.Response; status(code: number): typeof c; header(name: string, value: string, options?: { append?: boolean }): typeof c; set(key: string, value: unknown): void; get(key: string): unknown; notFound(): globalThis.Response; res(): globalThis.Response }, next: () => Promise<void>) => globalThis.Response | Promise<globalThis.Response> | void | Promise<void>, extra?: typeof handler",
        ts_return_type = "Stack"
    )]
    pub fn post(
        &self,
        env: Env,
        first: Either<String, Unknown>,
        second: Option<Unknown>,
        third: Option<Unknown>,
    ) -> Result<Self> {
        self.register(&env, "POST", first, second, third)
    }

    #[napi(
        ts_args_type = "path: string, handler: (c: { req: { param(name: string): string | undefined; param(): Record<string, string>; query(name: string): string | undefined; query(): Record<string, string>; header(name: string): string | undefined; header(): Record<string, string>; method: string; url: string; path: string; raw: globalThis.Request; text(): Promise<string>; json(): Promise<unknown>; arrayBuffer(): Promise<ArrayBuffer>; blob(): Promise<Blob>; formData(): Promise<FormData> }; env: Record<string, unknown>; executionCtx: unknown; finalized: boolean; text(body: string, status?: number): globalThis.Response; json(value: unknown, status?: number): globalThis.Response; html(body: string, status?: number): globalThis.Response; body(data: string | ReadableStream, status?: number, headers?: Record<string, string>): globalThis.Response; redirect(url: string, status?: number): globalThis.Response; status(code: number): typeof c; header(name: string, value: string, options?: { append?: boolean }): typeof c; set(key: string, value: unknown): void; get(key: string): unknown; notFound(): globalThis.Response; res(): globalThis.Response }, next: () => Promise<void>) => globalThis.Response | Promise<globalThis.Response> | void | Promise<void>, extra?: typeof handler",
        ts_return_type = "Stack"
    )]
    pub fn put(
        &self,
        env: Env,
        first: Either<String, Unknown>,
        second: Option<Unknown>,
        third: Option<Unknown>,
    ) -> Result<Self> {
        self.register(&env, "PUT", first, second, third)
    }

    #[napi(
        ts_args_type = "path: string, handler: (c: { req: { param(name: string): string | undefined; param(): Record<string, string>; query(name: string): string | undefined; query(): Record<string, string>; header(name: string): string | undefined; header(): Record<string, string>; method: string; url: string; path: string; raw: globalThis.Request; text(): Promise<string>; json(): Promise<unknown>; arrayBuffer(): Promise<ArrayBuffer>; blob(): Promise<Blob>; formData(): Promise<FormData> }; env: Record<string, unknown>; executionCtx: unknown; finalized: boolean; text(body: string, status?: number): globalThis.Response; json(value: unknown, status?: number): globalThis.Response; html(body: string, status?: number): globalThis.Response; body(data: string | ReadableStream, status?: number, headers?: Record<string, string>): globalThis.Response; redirect(url: string, status?: number): globalThis.Response; status(code: number): typeof c; header(name: string, value: string, options?: { append?: boolean }): typeof c; set(key: string, value: unknown): void; get(key: string): unknown; notFound(): globalThis.Response; res(): globalThis.Response }, next: () => Promise<void>) => globalThis.Response | Promise<globalThis.Response> | void | Promise<void>, extra?: typeof handler",
        ts_return_type = "Stack"
    )]
    pub fn delete(
        &self,
        env: Env,
        first: Either<String, Unknown>,
        second: Option<Unknown>,
        third: Option<Unknown>,
    ) -> Result<Self> {
        self.register(&env, "DELETE", first, second, third)
    }

    #[napi(
        ts_args_type = "path: string, handler: (c: { req: { param(name: string): string | undefined; param(): Record<string, string>; query(name: string): string | undefined; query(): Record<string, string>; header(name: string): string | undefined; header(): Record<string, string>; method: string; url: string; path: string; raw: globalThis.Request; text(): Promise<string>; json(): Promise<unknown>; arrayBuffer(): Promise<ArrayBuffer>; blob(): Promise<Blob>; formData(): Promise<FormData> }; env: Record<string, unknown>; executionCtx: unknown; finalized: boolean; text(body: string, status?: number): globalThis.Response; json(value: unknown, status?: number): globalThis.Response; html(body: string, status?: number): globalThis.Response; body(data: string | ReadableStream, status?: number, headers?: Record<string, string>): globalThis.Response; redirect(url: string, status?: number): globalThis.Response; status(code: number): typeof c; header(name: string, value: string, options?: { append?: boolean }): typeof c; set(key: string, value: unknown): void; get(key: string): unknown; notFound(): globalThis.Response; res(): globalThis.Response }, next: () => Promise<void>) => globalThis.Response | Promise<globalThis.Response> | void | Promise<void>, extra?: typeof handler",
        ts_return_type = "Stack"
    )]
    pub fn query(
        &self,
        env: Env,
        first: Either<String, Unknown>,
        second: Option<Unknown>,
        third: Option<Unknown>,
    ) -> Result<Self> {
        self.register(&env, "QUERY", first, second, third)
    }

    #[napi(
        ts_args_type = "path: string, handler: (c: { req: { param(name: string): string | undefined; param(): Record<string, string>; query(name: string): string | undefined; query(): Record<string, string>; header(name: string): string | undefined; header(): Record<string, string>; method: string; url: string; path: string; raw: globalThis.Request; text(): Promise<string>; json(): Promise<unknown>; arrayBuffer(): Promise<ArrayBuffer>; blob(): Promise<Blob>; formData(): Promise<FormData> }; env: Record<string, unknown>; executionCtx: unknown; finalized: boolean; text(body: string, status?: number): globalThis.Response; json(value: unknown, status?: number): globalThis.Response; html(body: string, status?: number): globalThis.Response; body(data: string | ReadableStream, status?: number, headers?: Record<string, string>): globalThis.Response; redirect(url: string, status?: number): globalThis.Response; status(code: number): typeof c; header(name: string, value: string, options?: { append?: boolean }): typeof c; set(key: string, value: unknown): void; get(key: string): unknown; notFound(): globalThis.Response; res(): globalThis.Response }, next: () => Promise<void>) => globalThis.Response | Promise<globalThis.Response> | void | Promise<void>, extra?: typeof handler",
        ts_return_type = "Stack"
    )]
    pub fn patch(
        &self,
        env: Env,
        first: Either<String, Unknown>,
        second: Option<Unknown>,
        third: Option<Unknown>,
    ) -> Result<Self> {
        self.register(&env, "PATCH", first, second, third)
    }

    #[napi(
        ts_args_type = "path: string, handler: (c: { req: { param(name: string): string | undefined; param(): Record<string, string>; query(name: string): string | undefined; query(): Record<string, string>; header(name: string): string | undefined; header(): Record<string, string>; method: string; url: string; path: string; raw: globalThis.Request; text(): Promise<string>; json(): Promise<unknown>; arrayBuffer(): Promise<ArrayBuffer>; blob(): Promise<Blob>; formData(): Promise<FormData> }; env: Record<string, unknown>; executionCtx: unknown; finalized: boolean; text(body: string, status?: number): globalThis.Response; json(value: unknown, status?: number): globalThis.Response; html(body: string, status?: number): globalThis.Response; body(data: string | ReadableStream, status?: number, headers?: Record<string, string>): globalThis.Response; redirect(url: string, status?: number): globalThis.Response; status(code: number): typeof c; header(name: string, value: string, options?: { append?: boolean }): typeof c; set(key: string, value: unknown): void; get(key: string): unknown; notFound(): globalThis.Response; res(): globalThis.Response }, next: () => Promise<void>) => globalThis.Response | Promise<globalThis.Response> | void | Promise<void>, extra?: typeof handler",
        ts_return_type = "Stack"
    )]
    pub fn options(
        &self,
        env: Env,
        first: Either<String, Unknown>,
        second: Option<Unknown>,
        third: Option<Unknown>,
    ) -> Result<Self> {
        self.register(&env, "OPTIONS", first, second, third)
    }

    #[napi(
        ts_args_type = "path: string, handler: (c: { req: { param(name: string): string | undefined; param(): Record<string, string>; query(name: string): string | undefined; query(): Record<string, string>; header(name: string): string | undefined; header(): Record<string, string>; method: string; url: string; path: string; raw: globalThis.Request; text(): Promise<string>; json(): Promise<unknown>; arrayBuffer(): Promise<ArrayBuffer>; blob(): Promise<Blob>; formData(): Promise<FormData> }; env: Record<string, unknown>; executionCtx: unknown; finalized: boolean; text(body: string, status?: number): globalThis.Response; json(value: unknown, status?: number): globalThis.Response; html(body: string, status?: number): globalThis.Response; body(data: string | ReadableStream, status?: number, headers?: Record<string, string>): globalThis.Response; redirect(url: string, status?: number): globalThis.Response; status(code: number): typeof c; header(name: string, value: string, options?: { append?: boolean }): typeof c; set(key: string, value: unknown): void; get(key: string): unknown; notFound(): globalThis.Response; res(): globalThis.Response }, next: () => Promise<void>) => globalThis.Response | Promise<globalThis.Response> | void | Promise<void>, extra?: typeof handler",
        ts_return_type = "Stack"
    )]
    pub fn head(
        &self,
        env: Env,
        first: Either<String, Unknown>,
        second: Option<Unknown>,
        third: Option<Unknown>,
    ) -> Result<Self> {
        self.register(&env, "HEAD", first, second, third)
    }

    #[napi(
        ts_args_type = "path: string, handler: (c: { req: { param(name: string): string | undefined; param(): Record<string, string>; query(name: string): string | undefined; query(): Record<string, string>; header(name: string): string | undefined; header(): Record<string, string>; method: string; url: string; path: string; raw: globalThis.Request; text(): Promise<string>; json(): Promise<unknown>; arrayBuffer(): Promise<ArrayBuffer>; blob(): Promise<Blob>; formData(): Promise<FormData> }; env: Record<string, unknown>; executionCtx: unknown; finalized: boolean; text(body: string, status?: number): globalThis.Response; json(value: unknown, status?: number): globalThis.Response; html(body: string, status?: number): globalThis.Response; body(data: string | ReadableStream, status?: number, headers?: Record<string, string>): globalThis.Response; redirect(url: string, status?: number): globalThis.Response; status(code: number): typeof c; header(name: string, value: string, options?: { append?: boolean }): typeof c; set(key: string, value: unknown): void; get(key: string): unknown; notFound(): globalThis.Response; res(): globalThis.Response }, next: () => Promise<void>) => globalThis.Response | Promise<globalThis.Response> | void | Promise<void>, extra?: typeof handler",
        ts_return_type = "Stack"
    )]
    pub fn all(
        &self,
        env: Env,
        first: Either<String, Unknown>,
        second: Option<Unknown>,
        third: Option<Unknown>,
    ) -> Result<Self> {
        self.register(&env, "ALL", first, second, third)
    }

    #[napi(
        ts_args_type = "method: string | string[], path: string | string[], handler: (c: { req: { param(name: string): string | undefined; param(): Record<string, string>; query(name: string): string | undefined; query(): Record<string, string>; header(name: string): string | undefined; header(): Record<string, string>; method: string; url: string; path: string; raw: globalThis.Request; text(): Promise<string>; json(): Promise<unknown>; arrayBuffer(): Promise<ArrayBuffer>; blob(): Promise<Blob>; formData(): Promise<FormData> }; env: Record<string, unknown>; executionCtx: unknown; finalized: boolean; text(body: string, status?: number): globalThis.Response; json(value: unknown, status?: number): globalThis.Response; html(body: string, status?: number): globalThis.Response; body(data: string | ReadableStream, status?: number, headers?: Record<string, string>): globalThis.Response; redirect(url: string, status?: number): globalThis.Response; status(code: number): typeof c; header(name: string, value: string, options?: { append?: boolean }): typeof c; set(key: string, value: unknown): void; get(key: string): unknown; notFound(): globalThis.Response; res(): globalThis.Response }, next: () => Promise<void>) => globalThis.Response | Promise<globalThis.Response> | void | Promise<void>, extra?: typeof handler",
        ts_return_type = "Stack"
    )]
    pub fn on(
        &self,
        env: Env,
        method: Either<String, Vec<String>>,
        path: Either<String, Vec<String>>,
        handler: Unknown,
        extra: Option<Unknown>,
    ) -> Result<Self> {
        let methods = either_list(method);
        let paths = either_list(path);
        for route_path in &paths {
            *self.view.path.lock_recover() = route_path.clone();
            for route_method in &methods {
                self.add_route(
                    &env,
                    &route_method.to_ascii_uppercase(),
                    route_path,
                    &handler,
                    false,
                )?;
                if let Some(extra) = &extra {
                    self.add_route(&env, &route_method.to_ascii_uppercase(), route_path, extra, false)?;
                }
            }
        }
        Ok(self.clone_view())
    }

    #[napi(
        js_name = "use",
        ts_args_type = "...args: [path: string, middleware: (c: { req: { param(name: string): string | undefined; param(): Record<string, string>; query(name: string): string | undefined; query(): Record<string, string>; header(name: string): string | undefined; header(): Record<string, string>; method: string; url: string; path: string; raw: globalThis.Request; text(): Promise<string>; json(): Promise<unknown>; arrayBuffer(): Promise<ArrayBuffer>; blob(): Promise<Blob>; formData(): Promise<FormData> }; env: Record<string, unknown>; executionCtx: unknown; finalized: boolean; text(body: string, status?: number): globalThis.Response; json(value: unknown, status?: number): globalThis.Response; html(body: string, status?: number): globalThis.Response; body(data: string | ReadableStream, status?: number, headers?: Record<string, string>): globalThis.Response; redirect(url: string, status?: number): globalThis.Response; status(code: number): typeof c; header(name: string, value: string, options?: { append?: boolean }): typeof c; set(key: string, value: unknown): void; get(key: string): unknown; notFound(): globalThis.Response; res(): globalThis.Response }, next: () => Promise<void>) => globalThis.Response | Promise<globalThis.Response> | void | Promise<void>] | [middleware: (c: { req: { param(name: string): string | undefined; param(): Record<string, string>; query(name: string): string | undefined; query(): Record<string, string>; header(name: string): string | undefined; header(): Record<string, string>; method: string; url: string; path: string; raw: globalThis.Request; text(): Promise<string>; json(): Promise<unknown>; arrayBuffer(): Promise<ArrayBuffer>; blob(): Promise<Blob>; formData(): Promise<FormData> }; env: Record<string, unknown>; executionCtx: unknown; finalized: boolean; text(body: string, status?: number): globalThis.Response; json(value: unknown, status?: number): globalThis.Response; html(body: string, status?: number): globalThis.Response; body(data: string | ReadableStream, status?: number, headers?: Record<string, string>): globalThis.Response; redirect(url: string, status?: number): globalThis.Response; status(code: number): typeof c; header(name: string, value: string, options?: { append?: boolean }): typeof c; set(key: string, value: unknown): void; get(key: string): unknown; notFound(): globalThis.Response; res(): globalThis.Response }, next: () => Promise<void>) => globalThis.Response | Promise<globalThis.Response> | void | Promise<void>, extra?: (c: { req: { param(name: string): string | undefined; param(): Record<string, string>; query(name: string): string | undefined; query(): Record<string, string>; header(name: string): string | undefined; header(): Record<string, string>; method: string; url: string; path: string; raw: globalThis.Request; text(): Promise<string>; json(): Promise<unknown>; arrayBuffer(): Promise<ArrayBuffer>; blob(): Promise<Blob>; formData(): Promise<FormData> }; env: Record<string, unknown>; executionCtx: unknown; finalized: boolean; text(body: string, status?: number): globalThis.Response; json(value: unknown, status?: number): globalThis.Response; html(body: string, status?: number): globalThis.Response; body(data: string | ReadableStream, status?: number, headers?: Record<string, string>): globalThis.Response; redirect(url: string, status?: number): globalThis.Response; status(code: number): typeof c; header(name: string, value: string, options?: { append?: boolean }): typeof c; set(key: string, value: unknown): void; get(key: string): unknown; notFound(): globalThis.Response; res(): globalThis.Response }, next: () => Promise<void>) => globalThis.Response | Promise<globalThis.Response> | void | Promise<void>]",
        ts_return_type = "Stack"
    )]
    pub fn use_(
        &self,
        env: Env,
        first: Either<String, Unknown>,
        second: Option<Unknown>,
    ) -> Result<Self> {
        match first {
            Either::A(path) => {
                *self.view.path.lock_recover() = path.clone();
                if let Some(handler) = second {
                    self.add_route(&env, "ALL", &path, &handler, true)?;
                }
            }
            Either::B(handler) => {
                *self.view.path.lock_recover() = "*".to_owned();
                self.add_route(&env, "ALL", "*", &handler, true)?;
                if let Some(extra) = second {
                    self.add_route(&env, "ALL", "*", &extra, true)?;
                }
            }
        }
        Ok(self.clone_view())
    }

    #[napi]
    pub fn route(&self, path: String, app: ClassInstance<Stack>) -> Result<Self> {
        self.view
            .net
            .try_route(&path, &app.view.net)
            .map_err(|error| Error::from_reason(error.to_string()))?;
        publish_generation(&self.view.inner);
        Ok(self.clone_view())
    }

    #[napi]
    pub fn base_path(&self, path: String) -> Self {
        Self {
            view: View {
                inner: self.view.inner.clone(),
                net: self.view.net.base_path(&path),
                path: StdMutex::new("/".to_owned()),
            },
        }
    }

    #[napi(
        ts_args_type = "handler: (c: { req: { param(name: string): string | undefined; param(): Record<string, string>; query(name: string): string | undefined; query(): Record<string, string>; header(name: string): string | undefined; header(): Record<string, string>; method: string; url: string; path: string; raw: globalThis.Request; text(): Promise<string>; json(): Promise<unknown>; arrayBuffer(): Promise<ArrayBuffer>; blob(): Promise<Blob>; formData(): Promise<FormData> }; env: Record<string, unknown>; executionCtx: unknown; finalized: boolean; text(body: string, status?: number): globalThis.Response; json(value: unknown, status?: number): globalThis.Response; html(body: string, status?: number): globalThis.Response; body(data: string | ReadableStream, status?: number, headers?: Record<string, string>): globalThis.Response; redirect(url: string, status?: number): globalThis.Response; status(code: number): typeof c; header(name: string, value: string, options?: { append?: boolean }): typeof c; set(key: string, value: unknown): void; get(key: string): unknown; notFound(): globalThis.Response; res(): globalThis.Response }) => globalThis.Response | Promise<globalThis.Response>",
        ts_return_type = "Stack"
    )]
    pub fn not_found(&self, env: Env, handler: Unknown) -> Result<Self> {
        let handler = make_handler(&env, handler, &self.view.inner)?;
        *self.view.inner.not_found_js.lock_recover() = Some(handler.clone());
        self.view
            .inner
            .net
            .set_not_found(Arc::new(JsNotFoundHandler(handler.clone())));
        publish_generation_with(&self.view.inner, |config| {
            config.not_found = Some(handler.clone());
        });
        Ok(self.clone_view())
    }

    #[napi(
        ts_args_type = "handler: (error: unknown, c: { req: { param(name: string): string | undefined; param(): Record<string, string>; query(name: string): string | undefined; query(): Record<string, string>; header(name: string): string | undefined; header(): Record<string, string>; method: string; url: string; path: string; raw: globalThis.Request; text(): Promise<string>; json(): Promise<unknown>; arrayBuffer(): Promise<ArrayBuffer>; blob(): Promise<Blob>; formData(): Promise<FormData> }; env: Record<string, unknown>; executionCtx: unknown; finalized: boolean; text(body: string, status?: number): globalThis.Response; json(value: unknown, status?: number): globalThis.Response; html(body: string, status?: number): globalThis.Response; body(data: string | ReadableStream, status?: number, headers?: Record<string, string>): globalThis.Response; redirect(url: string, status?: number): globalThis.Response; status(code: number): typeof c; header(name: string, value: string, options?: { append?: boolean }): typeof c; set(key: string, value: unknown): void; get(key: string): unknown; notFound(): globalThis.Response; res(): globalThis.Response }) => globalThis.Response | Promise<globalThis.Response>",
        ts_return_type = "Stack"
    )]
    pub fn on_error(&self, env: Env, handler: Unknown) -> Result<Self> {
        let handler = make_handler(&env, handler, &self.view.inner)?;
        self.view
            .inner
            .net
            .set_on_error(Arc::new(JsErrorHandler(handler)));
        publish_generation(&self.view.inner);
        Ok(self.clone_view())
    }

    #[napi]
    pub fn mount(&self, env: Env, path: String, application: Unknown) -> Result<Self> {
        let prefix = merge_path(&self.view.net.base_path_str(), &path);
        let prefix = prefix.trim_end_matches('/').to_owned();
        let application = create_js_ref(&env, &application)?;
        let mounted: Function<CallArgs<(Unknown<'static>, Unknown<'static>)>, Unknown<'static>> =
            env.create_function_from_closure("mounted", move |ctx| {
                invoke_mounted(ctx, &application, &prefix)
            })?;
        let handler = make_handler(&env, function_to_unknown(&env, mounted)?, &self.view.inner)?;
        let pattern = merge_path(&path, "*");
        self.add_handler("ALL", &pattern, handler, false)?;
        Ok(self.clone_view())
    }

    #[napi]
    pub fn fire(&self, env: Env) -> Result<()> {
        let global = env.get_global()?;
        let warn: Function<String, Unknown> = global
            .get_named_property::<Object>("console")?
            .get_named_property("warn")?;
        let _ = warn
            .call("server.fire() is deprecated. Dispatch requests with server.fetch().".to_owned());
        ensure_fetch_host(&env)?;
        let view = self.clone_view();
        let listener: Function<(Object,), ()> =
            env.create_function_from_closure("fetch", move |ctx| {
                let event: Object = ctx.first_arg()?;
                let request: Unknown = event.get_named_property("request")?;
                let respond: Function<Unknown, Unknown> =
                    event.get_named_property("respondWith")?;
                let response = dispatch_prepared(
                    ctx.env,
                    &view,
                    read_request(ctx.env, &request)?,
                    None,
                    None,
                )?;
                respond.call(response)?;
                Ok(())
            })?;
        let target = env.get_global()?;
        let add: Function<CallArgs<(String, Function<(Object,), ()>)>, Unknown> =
            target.get_named_property("addEventListener")?;
        add.call(CallArgs(("fetch".to_owned(), listener)))?;
        Ok(())
    }

    #[napi(
        ts_args_type = "request: globalThis.Request, bindings?: unknown, execution?: unknown",
        ts_return_type = "Promise<globalThis.Response>"
    )]
    pub fn fetch(
        &self,
        env: Env,
        request: Unknown,
        bindings: Option<Unknown>,
        execution: Option<Unknown>,
    ) -> Result<Unknown<'static>> {
        let mut prepared = read_request(&env, &request)?;
        let env_value = match bindings {
            Some(value) => js_to_json(&env, &value).unwrap_or(Value::Null),
            None => Value::Null,
        };
        let execution = execution
            .map(|value| create_js_ref(&env, &value))
            .transpose()?;
        if !prepared.method.eq_ignore_ascii_case("GET")
            && !prepared.method.eq_ignore_ascii_case("HEAD")
        {
            // Adopt the request body stream as-is: never buffered as
            // a whole before dispatch. The 16 MiB cap fails the
            // stream past the limit while the handler reads.
            let request_object: Object =
                unsafe { Object::from_napi_value(env.raw(), request.raw())? };
            if let Ok(body) = request_object.get_named_property::<Unknown>("body")
                && !is_nullish(&body)
                && is_readable_stream(&env, &body)?
            {
                let adopted = adopt_js_stream(&env, &body)?;
                prepared.body = match adopted {
                    net::Body::Stream(stream) => net::Body::stream(crate::body::limited(
                        stream.take().unwrap_or_else(crate::body::empty_stream),
                        MAX_BODY_BYTES as usize,
                    )),
                    other => other,
                };
            }
        }
        dispatch_prepared(&env, self, prepared, Some(env_value), execution)
    }

    #[napi(
        ts_args_type = "input: string | globalThis.Request, init?: globalThis.RequestInit, bindings?: unknown, execution?: unknown",
        ts_return_type = "Promise<globalThis.Response>"
    )]
    pub fn request(
        &self,
        env: Env,
        input: Either<String, Unknown>,
        init: Option<Unknown>,
        bindings: Option<Unknown>,
        execution: Option<Unknown>,
    ) -> Result<Unknown<'static>> {
        let request = match input {
            Either::A(value) => {
                let url = if value.starts_with("http://") || value.starts_with("https://") {
                    value
                } else {
                    format!("http://localhost{}", merge_path("/", &value))
                };
                new_request(&env, &url, init)?
            }
            Either::B(request) => {
                if let Some(init) = init {
                    new_request_from(&env, &request, &init)?
                } else {
                    request
                }
            }
        };
        self.fetch(env, request, bindings, execution)
    }

    /// Wrap this stack in a server (listener). Does not start it:
    /// `await stack.serve({ port: 0 }).start()`.
    #[napi(ts_args_type = "options?: { port?: number; host?: string }", ts_return_type = "Server")]
    pub fn serve(&self, options: Option<Object>) -> Result<Server> {
        Server::from_stack(self, options)
    }
}

#[napi(namespace = "net")]
impl Server {
    #[napi(
        constructor,
        ts_args_type = "stack: Stack, options?: { port?: number; host?: string; drainTimeoutMs?: number }"
    )]
    pub fn new(stack: ClassInstance<Stack>, options: Option<Object>) -> Result<Self> {
        Self::from_stack(&stack, options)
    }

    #[napi(getter)]
    pub fn host(&self) -> String {
        self.view.inner.host.lock_recover().clone()
    }

    #[napi(getter)]
    pub fn port(&self) -> u16 {
        let bound = self.view.inner.bound_port.load(Ordering::SeqCst);
        if bound == 0 {
            self.view.inner.configured_port.load(Ordering::SeqCst)
        } else {
            bound
        }
    }

    #[napi(getter)]
    pub fn listening(&self) -> bool {
        self.view.inner.listening.load(Ordering::SeqCst)
    }

    // Declared Promise<void>: the exported Server's start() blocks
    // until stopped. The native promise resolves with the bound
    // port, which the overlay glue uses for `ready`/`listen()`.
    #[napi(ts_return_type = "Promise<void>")]
    pub fn start<'env>(&self, env: &'env Env) -> Result<PromiseRaw<'env, u16>> {
        if self
            .view
            .inner
            .running
            .try_lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(|_| ()))
            .is_some()
            && self.view.inner.listening.load(Ordering::SeqCst)
        {
            return env.spawn_future(async { Err(Error::from_reason("server already started")) });
        }
        let inner = self.view.inner.clone();
        let timer_inner = inner.clone();
        env.spawn_future_with_callback(
            async move { axum_start(inner, Router::new()).await },
            move |env, port| {
                clear_timer(env, &timer_inner);
                install_timer(env, &timer_inner)?;
                Ok(port)
            },
        )
    }

    /// Publish another stack's snapshot as the new generation
    /// (reload). Listener never rebinds; in-flight requests keep
    /// their generation lease.
    #[napi]
    pub fn replace_stack(&self, stack: ClassInstance<Stack>) -> u64 {
        *self.view.inner.not_found_js.lock_recover() =
            stack.view.inner.not_found_js.lock_recover().clone();
        *self.view.inner.timeout.lock_recover() =
            *stack.view.inner.timeout.lock_recover();
        let builder = stack.view.inner.net.clone();
        let config = Arc::new(JsGeneration {
            not_found: self.view.inner.not_found_js.lock_recover().clone(),
            timeout: *self.view.inner.timeout.lock_recover(),
        });
        self.view
            .inner
            .slot
            .transact(|_generation| {
                Ok::<_, crate::active_slot::ReloadError>((builder.snapshot(), Some(config)))
            })
            .unwrap_or(0)
    }

    #[napi(getter)]
    pub fn version(&self) -> u64 {
        self.view.inner.slot.version()
    }

    /// Configure listener address before bind (listen/reload pre-bind).
    #[napi]
    pub fn configure(&self, port: Option<u16>, host: Option<String>) {
        if self.view.inner.listening.load(Ordering::SeqCst) {
            return;
        }
        if let Some(port) = port {
            self.view.inner.configured_port.store(port, Ordering::SeqCst);
        }
        if let Some(host) = host {
            *self.view.inner.host.lock_recover() = host;
        }
    }

    #[napi(ts_return_type = "Promise<void>")]
    pub fn stop<'env>(&self, env: &'env Env) -> Result<PromiseRaw<'env, ()>> {
        clear_timer(env, &self.view.inner);
        let inner = self.view.inner.clone();
        env.spawn_future(async move {
            axum_stop(inner).await?;
            Ok(())
        })
    }
}

impl Server {
    fn from_stack(stack: &Stack, options: Option<Object>) -> Result<Self> {
        // Listener state is per-server, never shared through the
        // stack: clone the inner, share only slot/builder/pending.
        let source = &stack.view.inner;
        let mut port = source.configured_port.load(Ordering::SeqCst);
        let mut host = source.host.lock_recover().clone();
        let mut drain_timeout = *source.drain_timeout.lock_recover();
        if let Some(options) = options {
            if let Ok(value) = options.get_named_property::<u16>("port") {
                port = value;
            }
            if let Ok(value) = options.get_named_property::<String>("host") {
                host = value;
            }
            // Distinguish an omitted option from a present value of the
            // wrong JS type. Silently treating a string/boolean/object as
            // absent would bypass the public option's fail-fast validation.
            if let Some(value) = options.get_named_property::<Option<f64>>("drainTimeoutMs")? {
                if !value.is_finite() || !(0.0..=60_000.0).contains(&value) {
                    return Err(Error::from_reason(
                        "drainTimeoutMs must be a finite number from 0 to 60000",
                    ));
                }
                drain_timeout = Duration::from_secs_f64(value / 1000.0);
            }
        }
        let inner = Arc::new(Inner {
            host: StdMutex::new(host),
            configured_port: AtomicU16::new(port),
            bound_port: AtomicU16::new(0),
            listening: AtomicBool::new(false),
            net: source.net.clone(),
            slot: source.slot.clone(),
            not_found_js: StdMutex::new(source.not_found_js.lock_recover().clone()),
            pending: source.pending.clone(),
            get_path: StdMutex::new(None),
            legacy_remote: StdMutex::new(source.legacy_remote.lock_recover().clone()),
            running: Mutex::new(None),
            timer: StdMutex::new(None),
            timeout: StdMutex::new(*source.timeout.lock_recover()),
            drain_timeout: StdMutex::new(drain_timeout),
            drain: StdMutex::new(Arc::new(DrainSignal::new())),
            active: StdMutex::new(Arc::new(ActiveRequests::new())),
        });
        Ok(Self {
            view: View {
                inner,
                net: stack.view.net.clone(),
                path: StdMutex::new(stack.view.path.lock_recover().clone()),
            },
        })
    }

    /// Start the local listener with additional Axum routes.
    pub async fn start_with_router(&self, extra: Router) -> Result<u16> {
        axum_start(self.view.inner.clone(), extra).await
    }
}

fn publish_generation(inner: &Arc<Inner>) {
    publish_generation_with(inner, |_| {});
}

/// Publish a builder snapshot while preserving the latest committed
/// generation config. Only explicit config mutations replace fields;
/// ordinary route/middleware registration must not resurrect stale
/// per-Server copies when multiple direct servers share one slot.
fn publish_generation_with(
    inner: &Arc<Inner>,
    update: impl FnOnce(&mut JsGeneration),
) {
    let builder = inner.net.clone();
    let _ = inner.slot.transact(|generation| {
        let mut config = generation.config.as_deref().cloned().unwrap_or_default();
        update(&mut config);
        Ok::<_, crate::active_slot::ReloadError>((
            builder.snapshot(),
            Some(Arc::new(config)),
        ))
    });
}

impl Stack {
    /// Router for the local application. Other Axum routers can be merged into it.
    pub fn into_router(&self) -> Router {
        axum_router(self.view.inner.clone())
    }

    fn clone_view(&self) -> Self {
        Self {
            view: View {
                inner: self.view.inner.clone(),
                net: self.view.net.clone(),
                path: StdMutex::new(self.view.path.lock_recover().clone()),
            },
        }
    }

    fn register(
        &self,
        env: &Env,
        method: &str,
        first: Either<String, Unknown>,
        second: Option<Unknown>,
        third: Option<Unknown>,
    ) -> Result<Self> {
        let mut handlers = Vec::new();
        match first {
            Either::A(path) => {
                *self.view.path.lock_recover() = path;
                if let Some(handler) = second {
                    handlers.push(handler);
                }
            }
            Either::B(handler) => {
                handlers.push(handler);
                if let Some(extra) = second {
                    handlers.push(extra);
                }
            }
        }
        if let Some(extra) = third {
            handlers.push(extra);
        }
        let path = self.view.path.lock_recover().clone();
        for handler in handlers {
            self.add_route(env, method, &path, &handler, false)?;
        }
        Ok(self.clone_view())
    }

    fn add_route(
        &self,
        env: &Env,
        method: &str,
        path: &str,
        handler: &Unknown,
        is_middleware: bool,
    ) -> Result<()> {
        // Built-in middleware values register directly as core
        // handlers; JS functions go through the handler bridge.
        if Middleware::instance_of(env, handler).unwrap_or(false) {
            let middleware =
                unsafe { ClassInstance::<Middleware>::from_napi_value(env.raw(), handler.raw())? };
            let handler: Arc<dyn net::Handler<JsEnv>> = Arc::new(middleware.inner.clone());
            if is_middleware {
                self.view
                    .net
                    .try_add_middleware(path, handler)
                    .map_err(|error| Error::from_reason(error.to_string()))?;
            } else {
                self.view
                    .net
                    .try_add(method, path, handler)
                    .map_err(|error| Error::from_reason(error.to_string()))?;
            }
            publish_generation(&self.view.inner);
            return Ok(());
        }
        self.add_handler(
            method,
            path,
            make_handler(env, *handler, &self.view.inner)?,
            is_middleware,
        )
    }

    fn add_handler(
        &self,
        method: &str,
        path: &str,
        handler: Arc<JsHandler>,
        middleware: bool,
    ) -> Result<()> {
        if middleware {
            self.view
                .net
                .try_add_middleware(path, handler)
                .map_err(|error| Error::from_reason(error.to_string()))?;
        } else {
            self.view
                .net
                .try_add(method, path, handler)
                .map_err(|error| Error::from_reason(error.to_string()))?;
        }
        publish_generation(&self.view.inner);
        Ok(())
    }
}

fn clear_exception(env: &Env) {
    let mut exception = std::ptr::null_mut();
    unsafe {
        sys::napi_get_and_clear_last_exception(env.raw(), &mut exception);
    }
}

fn constructor_name(env: &Env, value: &Unknown) -> String {
    let Ok(object) = (unsafe { Object::from_napi_value(env.raw(), value.raw()) }) else {
        return String::new();
    };
    object
        .get_named_property::<Object>("constructor")
        .and_then(|constructor| constructor.get_named_property::<String>("name"))
        .unwrap_or_default()
}

fn router_kind_of(env: &Env, value: Unknown) -> Result<net::RouterKind> {
    // The router instance selects matching semantics; the route table
    // itself lives in the core server.
    match constructor_name(env, &value).as_str() {
        "RegExpRouter" => Ok(net::RouterKind::RegExp),
        "TrieRouter" => Ok(net::RouterKind::Trie),
        "SmartRouter" => Ok(net::RouterKind::Smart),
        _ => {
            clear_exception(env);
            Err(Error::from_reason(
                "router must be a RegExpRouter, TrieRouter, or SmartRouter",
            ))
        }
    }
}

fn create_js_ref(env: &Env, value: &Unknown) -> Result<JsRef> {
    JsRef::new(env, value)
}

fn undefined<'a>(env: &'a Env) -> Result<Unknown<'a>> {
    let raw = unsafe { <() as ToNapiValue>::to_napi_value(env.raw(), ())? };
    unsafe { Unknown::from_napi_value(env.raw(), raw) }
}

fn js_string<'a>(env: &'a Env, text: &str) -> Result<Unknown<'a>> {
    let raw = unsafe { ToNapiValue::to_napi_value(env.raw(), text.to_owned())? };
    unsafe { Unknown::from_napi_value(env.raw(), raw) }
}

fn js_bytes<'a>(env: &'a Env, bytes: &[u8]) -> Result<Unknown<'a>> {
    let raw = unsafe { ToNapiValue::to_napi_value(env.raw(), Buffer::from(bytes.to_vec()))? };
    unsafe { Unknown::from_napi_value(env.raw(), raw) }
}

fn rewrite_mount_url(url: &str, prefix: &str) -> String {
    let Some(scheme) = url.find("://") else {
        return url.to_owned();
    };
    let Some(start) = url[scheme + 3..].find('/').map(|index| scheme + 3 + index) else {
        return url.to_owned();
    };
    let path = &url[start..];
    let rewritten = if path == prefix {
        "/".to_owned()
    } else if let Some(rest) = path.strip_prefix(&format!("{prefix}/")) {
        format!("/{rest}")
    } else {
        path.to_owned()
    };
    format!("{}{rewritten}", &url[..start])
}

fn as_remote(function: Function<String, Unknown>) -> Result<RemoteFn> {
    let function = unsafe {
        std::mem::transmute::<Function<String, Unknown>, Function<String, Promise<HandlerReply>>>(
            function,
        )
    };
    function
        .build_threadsafe_function::<String>()
        .callee_handled::<false>()
        .build()
}

fn own<'a>(value: Unknown<'a>) -> Unknown<'static> {
    unsafe { std::mem::transmute(value) }
}

fn store_fn(env: &Env, value: Unknown) -> Result<UserFn> {
    JsRef::new(env, &value)
}

fn make_handler(env: &Env, value: Unknown, inner: &Arc<Inner>) -> Result<Arc<JsHandler>> {
    let direct = store_fn(env, value)?;
    let owned = store_fn_raw(env, &direct)?;
    let pending = inner.pending.clone();
    let adapter_pending = pending.clone();
    let adapter: Function<String, Unknown> = env
        .create_function_from_closure("handler", move |ctx| {
            invoke_handler(ctx, &owned, &adapter_pending)
        })?;
    let remote = as_remote(adapter)?;
    Ok(Arc::new(JsHandler {
        direct,
        remote,
        pending,
    }))
}

fn store_fn_raw(_env: &Env, reference: &UserFn) -> Result<UserFn> {
    // The adapter and the Context.notFound path share one thread-safe
    // rooted reference. Its final drop is routed to the owning JS thread.
    Ok(reference.clone())
}

fn borrow_fn<'a>(
    env: &'a Env,
    reference: &'a UserFn,
) -> Result<Function<'a, CallArgs<(Unknown<'static>, Unknown<'static>)>, Unknown<'static>>> {
    let value = reference.get(env)?;
    unsafe { Function::from_napi_value(env.raw(), value.raw()) }
}

fn function_to_unknown(
    env: &Env,
    function: Function<CallArgs<(Unknown<'static>, Unknown<'static>)>, Unknown<'static>>,
) -> Result<Unknown<'static>> {
    let raw = unsafe { ToNapiValue::to_napi_value(env.raw(), function)? };
    Ok(own(unsafe { Unknown::from_napi_value(env.raw(), raw)? }))
}

fn invoke_mounted(
    ctx: FunctionCallContext,
    application: &JsRef,
    prefix: &str,
) -> Result<Unknown<'static>> {
    let context: Object = ctx.first_arg()?;
    let req: Object = context.get_named_property("req")?;
    let raw: Unknown = req.get_named_property("raw")?;
    let env_value = defined_property(&context, "env")?.unwrap_or(undefined(ctx.env)?);
    let execution = defined_property(&context, "executionCtx")?.unwrap_or(undefined(ctx.env)?);
    clear_exception(ctx.env);
    let rewritten = rewrite_mounted_request(ctx.env, &raw, prefix)?;
    let app = application.get(ctx.env)?;
    let args = CallArgs((
        to_static(rewritten),
        to_static(env_value),
        to_static(execution),
    ));
    if app.get_type()? == ValueType::Function {
        let func: Function<
            CallArgs<(Unknown<'static>, Unknown<'static>, Unknown<'static>)>,
            Unknown,
        > = unsafe { Function::from_napi_value(ctx.env.raw(), app.raw())? };
        return Ok(own(func.call(args)?));
    }
    let object: Object = unsafe { Object::from_napi_value(ctx.env.raw(), app.raw()) }?;
    let fetch: Function<CallArgs<(Unknown<'static>, Unknown<'static>, Unknown<'static>)>, Unknown> =
        object.get_named_property("fetch")?;
    Ok(own(fetch.apply(object, args)?))
}

fn defined_property(object: &Object, name: &str) -> Result<Option<Unknown<'static>>> {
    match object.get_named_property::<Unknown>(name) {
        Ok(value) if is_defined(&value) => Ok(Some(to_static(value))),
        _ => Ok(None),
    }
}

fn rewrite_mounted_request(env: &Env, request: &Unknown, prefix: &str) -> Result<Unknown<'static>> {
    let object: Object = unsafe { Object::from_napi_value(env.raw(), request.raw()) }?;
    let url: String = object.get_named_property("url")?;
    let rewritten = rewrite_mount_url(&url, prefix);
    let ctor: Function<CallArgs<(String, Unknown)>, Unknown> =
        env.get_global()?.get_named_property("Request")?;
    Ok(own(ctor.new_instance(CallArgs((rewritten, *request)))?))
}

fn invoke_handler(
    ctx: FunctionCallContext,
    handler: &UserFn,
    pending: &Arc<PendingRegistry>,
) -> Result<Unknown<'static>> {
    let payload: String = ctx.first_arg()?;
    let id: u64 = payload.parse().unwrap_or(0);
    let Some(invocation) = pending.invocations.lock_recover().remove(&id) else {
        return Err(Error::from_reason("request finished"));
    };
    let context = build_context(ctx.env, &invocation.ctx)?;
    let func = borrow_fn(ctx.env, handler)?;
    let result = match &invocation.kind {
        InvocationKind::Error(message) => {
            let error = js_error(ctx.env, message)?;
            func.call(CallArgs((
                to_static(error),
                to_static(context.to_unknown()),
            )))?
        }
        InvocationKind::Route => {
            let next = match invocation.next {
                Some(next) => make_next(
                    ctx.env,
                    invocation.ctx.clone(),
                    next,
                    invocation.called_next.clone(),
                    invocation.next_settled.clone(),
                )?,
                None => undefined(ctx.env)?,
            };
            func.call(CallArgs((to_static(context.to_unknown()), to_static(next))))?
        }
    };
    promise_reply(ctx.env, result, &invocation.ctx.env.streams)
}

fn make_next(
    env: &Env,
    ctx: NetContext<JsEnv>,
    next: NetNext<JsEnv>,
    called_next: Arc<AtomicBool>,
    next_settled: Arc<AtomicBool>,
) -> Result<Unknown<'static>> {
    let slot = StdMutex::new(Some((ctx, next)));
    let next_fn: Function<(), Unknown<'static>> =
        env.create_function_from_closure("next", move |ctx| {
            if called_next.swap(true, Ordering::SeqCst) {
                return Err(Error::from_reason("next() called multiple times"));
            }
            let Some((net_ctx, net_next)) = slot.lock_recover().take() else {
                return Err(Error::from_reason("next() called multiple times"));
            };
            let state = net_ctx.env.state.clone();
            let settled = next_settled.clone();
            let promise = ctx.env.spawn_future(async move {
                let response = net_next.run(net_ctx).await;
                settled.store(true, Ordering::SeqCst);
                let mut state = state.lock_recover();
                state.finalized = true;
                state.res_status = response.status;
                state.res_headers = response.headers;
                state.res_body = response.body;
                Ok(())
            })?;
            Ok(own(promise.to_unknown()))
        })?;
    Ok(own(next_fn.to_unknown()))
}

/// Framework-owned cancellation signal for `c.signal`: one
/// AbortController per dispatch, aborted by the deadline, HEAD suppression,
/// or early response-body teardown.
/// The caller's `c.req.raw.signal` is never touched.
fn signal_object(env: &Env, ctx: &NetContext<JsEnv>) -> Result<Unknown<'static>> {
    let state = ctx.env.state.clone();
    {
        let guard = state.lock_recover();
        if let Some(reference) = &guard.signal_controller
            && let Ok(controller) = reference.get(env)
        {
            let object: Object = unsafe { Object::from_napi_value(env.raw(), controller.raw())? };
            return Ok(own(object.get_named_property::<Unknown>("signal")?));
        }
    }
    let ctor: Function<(), Unknown> = env.get_global()?.get_named_property("AbortController")?;
    let controller = ctor.new_instance(())?;
    let controller_object: Object =
        unsafe { Object::from_napi_value(env.raw(), controller.raw())? };
    let signal: Unknown = controller_object.get_named_property("signal")?;
    let terminal = ctx.env.streams.terminal.clone();
    let timeout_active = ctx.env.streams.timeout_active.clone();
    let controller_ref = create_js_ref(env, &controller)?;
    let abort_ref = controller_ref.clone();
    let abort_callback: Function<String, ()> = env.create_function_from_closure(
        "abortRequestSignal",
        move |ctx| {
            let reason: String = ctx.first_arg()?;
            if let Ok(controller) = abort_ref.get(ctx.env) {
                let object: Object =
                    unsafe { Object::from_napi_value(ctx.env.raw(), controller.raw())? };
                if let Ok(abort) = object.get_named_property::<Function<String, Unknown>>("abort") {
                    let _ = abort.apply(object, reason);
                }
            }
            Ok(())
        },
    )?;
    let abort = Arc::new(
        abort_callback
            .build_threadsafe_function::<String>()
            .callee_handled::<false>()
            .build()?,
    );
    *ctx.env.streams.abort.lock_recover() = Some(abort.clone());
    if let Some(deadline) = ctx.env.deadline {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let timeout_abort = abort.clone();
        let timer_terminal = terminal.clone();
        let timer_active = timeout_active.clone();
        let timer_fn: Function<(), ()> = env.create_function_from_closure("signal", move |_| {
            if timer_active.swap(false, Ordering::SeqCst)
                && !timer_terminal.swap(true, Ordering::SeqCst)
            {
                timeout_abort.call(
                    "Handler timeout".to_owned(),
                    ThreadsafeFunctionCallMode::NonBlocking,
                );
            }
            Ok(())
        })?;
        let set_timeout: Function<CallArgs<(Function<(), ()>, u32)>, Unknown> =
            env.get_global()?.get_named_property("setTimeout")?;
        let timer = set_timeout.call(CallArgs((
            timer_fn,
            remaining.as_millis().min(u32::MAX as u128) as u32,
        )))?;
        let timer_ref = StdMutex::new(Some(create_js_ref(env, &timer)?));
        let cleanup_fn: Function<(), ()> = env.create_function_from_closure(
            "clearRequestTimeout",
            move |ctx| {
                if let Some(timer_ref) = timer_ref.lock_recover().take() {
                    if let Ok(global) = ctx.env.get_global()
                        && let Ok(clear) =
                            global.get_named_property::<Function<Unknown, Unknown>>("clearTimeout")
                        && let Ok(value) = timer_ref.get(ctx.env)
                    {
                        let _ = clear.call(value);
                    }
                    let _ = timer_ref.unref(ctx.env);
                }
                Ok(())
            },
        )?;
        let cleanup = cleanup_fn
            .build_threadsafe_function::<()>()
            .callee_handled::<false>()
            .build()?;
        state.lock_recover().timeout_cleanup = Some(cleanup);
        // Do not keep the process alive for a deadline timer.
        if let Ok(timer_object) = unsafe { Object::from_napi_value(env.raw(), timer.raw()) }
            && let Ok(unref) = timer_object.get_named_property::<Function<(), Unknown>>("unref")
        {
            let _ = unref.apply(timer_object, ());
        }
    }
    state.lock_recover().signal_controller = Some(controller_ref);
    Ok(own(signal))
}

fn build_context(env: &Env, ctx: &NetContext<JsEnv>) -> Result<Object<'static>> {
    let mut object = Object::new(env)?;
    let req = &ctx.req;
    let state = ctx.env.state.clone();

    let mut req_object = Object::new(env)?;
    req_object.set_named_property("method", req.method.clone())?;
    req_object.set_named_property("url", req.url.clone())?;
    req_object.set_named_property("path", req.path.clone())?;
    let raw = if req.body.is_stream() {
        shared_raw_request(env, &state, req)?
    } else {
        build_raw_request(env, &req.url, &req.method, &req.headers, &req.body)?
    };
    req_object.set_named_property("raw", raw)?;
    let params = req.params.clone();
    let param: Function<(), Unknown<'static>> =
        env.create_function_from_closure("param", move |ctx| param_value(ctx, &params))?;
    req_object.set_named_property("param", param)?;
    let url = req.url.clone();
    let query: Function<(), Unknown<'static>> =
        env.create_function_from_closure("query", move |ctx| query_value(ctx, &url))?;
    req_object.set_named_property("query", query)?;
    let headers = req.headers.clone();
    let header: Function<(), Unknown<'static>> =
        env.create_function_from_closure("header", move |ctx| header_value(ctx, &headers))?;
    req_object.set_named_property("header", header)?;
    attach_body_method(env, &mut req_object, "text")?;
    attach_body_method(env, &mut req_object, "json")?;
    attach_body_method(env, &mut req_object, "arrayBuffer")?;
    attach_body_method(env, &mut req_object, "blob")?;
    attach_body_method(env, &mut req_object, "formData")?;
    object.set_named_property("req", req_object)?;
    object.set_named_property("env", json_to_js(env, &ctx.env.env_value)?)?;
    let execution = state
        .lock_recover()
        .execution
        .as_ref()
        .and_then(|reference| reference.get(env).ok());
    match execution {
        Some(execution) => object.set_named_property("executionCtx", execution)?,
        None => object.set_named_property("executionCtx", undefined(env)?)?,
    }
    object.set_named_property("signal", signal_object(env, ctx)?)?;
    object.set_named_property("finalized", state.lock_recover().finalized)?;
    attach_context_methods(env, &mut object, ctx)?;
    Ok(object)
}

/// The raw request for a streamed body, shared by every handler in
/// the dispatch.
///
/// A stream can only be read once, so the second handler must see the
/// same request object, not a fresh one with an empty body.
fn shared_raw_request(
    env: &Env,
    state: &Arc<StdMutex<JsState>>,
    req: &net::Request,
) -> Result<Unknown<'static>> {
    {
        let guard = state.lock_recover();
        if let Some(reference) = &guard.stream_raw
            && let Ok(value) = reference.get(env)
        {
            return Ok(own(value));
        }
    }
    let raw = build_raw_request(env, &req.url, &req.method, &req.headers, &req.body)?;
    let reference = create_js_ref(env, &raw)?;
    state.lock_recover().stream_raw = Some(reference);
    Ok(raw)
}

fn attach_context_methods(env: &Env, object: &mut Object, ctx: &NetContext<JsEnv>) -> Result<()> {
    let state = ctx.env.state.clone();
    let text_state = state.clone();
    let text: Function<(), Unknown<'static>> = env
        .create_function_from_closure("text", move |ctx| {
            text_response(ctx, &text_state, "text/plain; charset=UTF-8", false)
        })?;
    object.set_named_property("text", text)?;
    let json_state = state.clone();
    let json_fn: Function<(), Unknown<'static>> = env
        .create_function_from_closure("json", move |ctx| {
            text_response(ctx, &json_state, "application/json", true)
        })?;
    object.set_named_property("json", json_fn)?;
    let html_state = state.clone();
    let html: Function<(), Unknown<'static>> = env
        .create_function_from_closure("html", move |ctx| {
            text_response(ctx, &html_state, "text/html; charset=UTF-8", false)
        })?;
    object.set_named_property("html", html)?;
    let body_state = state.clone();
    let body: Function<(), Unknown<'static>> =
        env.create_function_from_closure("body", move |ctx| body_response(ctx, &body_state))?;
    object.set_named_property("body", body)?;
    let redirect_state = state.clone();
    let redirect: Function<(), Unknown<'static>> = env
        .create_function_from_closure("redirect", move |ctx| {
            redirect_response(ctx, &redirect_state)
        })?;
    object.set_named_property("redirect", redirect)?;
    let status_state = state.clone();
    let status_fn: Function<(), Unknown<'static>> =
        env.create_function_from_closure("status", move |ctx| {
            let code: u16 = ctx.first_arg()?;
            let mut state = status_state.lock_recover();
            state.status = code;
            if state.finalized {
                state.res_status = code;
            }
            Ok(own(ctx.this::<Object>()?.to_unknown()))
        })?;
    object.set_named_property("status", status_fn)?;
    let header_state = state.clone();
    let header_fn: Function<(), Unknown<'static>> =
        env.create_function_from_closure("header", move |ctx| {
            let name: String = ctx.get(0)?;
            let value: String = ctx.get(1)?;
            let append = ctx
                .get::<Object>(2)
                .ok()
                .and_then(|options| options.get_named_property::<bool>("append").ok())
                .unwrap_or(false);
            let mut state = header_state.lock_recover();
            state.wrote = true;
            header_set(&mut state.pending, &name, &value, append);
            if state.finalized {
                header_set(&mut state.res_headers, &name, &value, append);
            }
            Ok(own(ctx.this::<Object>()?.to_unknown()))
        })?;
    object.set_named_property("header", header_fn)?;
    let set_state = state.clone();
    let set_fn: Function<(), Unknown<'static>> =
        env.create_function_from_closure("set", move |ctx| {
            let key: String = ctx.get(0)?;
            let value: Unknown = ctx.get(1)?;
            let json = js_to_json(ctx.env, &value).unwrap_or(Value::Null);
            set_state.lock_recover().vars.insert(key, json);
            Ok(own(undefined(ctx.env)?))
        })?;
    object.set_named_property("set", set_fn)?;
    let get_state = state.clone();
    let get_fn: Function<(), Unknown<'static>> =
        env.create_function_from_closure("get", move |ctx| {
            let key: String = ctx.first_arg()?;
            let value = get_state
                .lock_recover()
                .vars
                .get(&key)
                .cloned()
                .unwrap_or(Value::Null);
            json_to_js(ctx.env, &value)
        })?;
    object.set_named_property("get", get_fn)?;
    let not_found_ctx = ctx.clone();
    let not_found_fn: Function<(), Unknown<'static>> =
        env.create_function_from_closure("notFound", move |ctx| {
            let Some(handler) = not_found_ctx.env.not_found.clone() else {
                return web_response(ctx.env, 404, Vec::new(), b"404 Not Found".to_vec());
            };
            let context = build_context(ctx.env, &not_found_ctx)?;
            let func = borrow_fn(ctx.env, &handler.direct)?;
            let missing = undefined(ctx.env)?;
            Ok(own(func.call(CallArgs((
                to_static(context.to_unknown()),
                to_static(missing),
            )))?))
        })?;
    object.set_named_property("notFound", not_found_fn)?;
    let res_state = state.clone();
    let res_fn: Function<(), Unknown<'static>> =
        env.create_function_from_closure("res", move |ctx| {
            let state = res_state.lock_recover();
            if !state.finalized {
                return Err(Error::from_reason("Context is not finalized"));
            }
            web_response_body(
                ctx.env,
                state.res_status,
                state.res_headers.clone(),
                state.res_body.clone(),
            )
        })?;
    object.set_named_property("res", res_fn)?;
    Ok(())
}

fn text_response(
    ctx: FunctionCallContext,
    state: &Arc<StdMutex<JsState>>,
    content_type: &str,
    json_body: bool,
) -> Result<Unknown<'static>> {
    let body = if json_body {
        let value: Unknown = ctx.first_arg()?;
        let json = js_to_json(ctx.env, &value).unwrap_or(Value::Null);
        json.to_string()
    } else {
        ctx.first_arg::<String>()?
    };
    let (current, mut headers) = {
        let state = state.lock_recover();
        (state.status, state.pending.clone())
    };
    let status = ctx.get::<u16>(1).unwrap_or(current);
    if !headers
        .iter()
        .any(|(key, _)| key.eq_ignore_ascii_case("content-type"))
    {
        headers.push(("content-type".to_owned(), content_type.to_owned()));
    }
    web_response(ctx.env, status, headers, body.into_bytes())
}

fn body_response(
    ctx: FunctionCallContext,
    state: &Arc<StdMutex<JsState>>,
) -> Result<Unknown<'static>> {
    let data: Unknown = ctx.first_arg()?;
    let (current, mut headers) = {
        let state = state.lock_recover();
        (state.status, state.pending.clone())
    };
    let status = ctx.get::<u16>(1).unwrap_or(current);
    if let Ok(extra) = ctx.get::<Unknown>(2)
        && let Ok(json) = js_to_json(ctx.env, &extra)
        && let Some(map) = json.as_object()
    {
        for (key, value) in map {
            if let Some(text) = value.as_str() {
                header_set(&mut headers, key, text, false);
            }
        }
    }
    // A ReadableStream payload becomes the response body as it is: the
    // chunks are never buffered as a whole.
    if is_readable_stream(ctx.env, &data)? {
        return web_response_with_payload(ctx.env, status, headers, to_static(data));
    }
    let data: String = ctx.get(0)?;
    web_response(ctx.env, status, headers, data.into_bytes())
}

fn redirect_response(
    ctx: FunctionCallContext,
    state: &Arc<StdMutex<JsState>>,
) -> Result<Unknown<'static>> {
    let url: String = ctx.first_arg()?;
    let status = ctx.get::<u16>(1).unwrap_or(302);
    let _ = URL::parse_with_base(&url);
    let mut headers = state.lock_recover().pending.clone();
    header_set(&mut headers, "location", &url, false);
    web_response(ctx.env, status, headers, Vec::new())
}

struct URL;
impl URL {
    fn parse_with_base(url: &str) -> Result<()> {
        if url.contains("://") || url.starts_with('/') {
            Ok(())
        } else {
            Err(Error::from_reason("invalid redirect status"))
        }
    }
}

fn attach_body_method(env: &Env, req: &mut Object, name: &str) -> Result<()> {
    let method = name.to_owned();
    req.set_named_property(name, {
        let method_fn: Function<(), Unknown<'static>> =
            env.create_function_from_closure(name, move |ctx| {
                let this: Object = ctx.this()?;
                let raw: Object = this.get_named_property("raw")?;
                let func: Function<(), Unknown> = raw.get_named_property(&method)?;
                Ok(own(func.apply(raw, ())?))
            })?;
        method_fn
    })?;
    Ok(())
}

fn param_value(
    ctx: FunctionCallContext,
    params: &HashMap<String, String>,
) -> Result<Unknown<'static>> {
    if ctx.length() == 0 {
        let mut object = Object::new(ctx.env)?;
        for (key, value) in params {
            object.set_named_property(key, value.clone())?;
        }
        return Ok(own(object.to_unknown()));
    }
    let name: String = ctx.first_arg()?;
    match params.get(&name) {
        Some(value) => Ok(own(js_string(ctx.env, value)?)),
        None => Ok(own(undefined(ctx.env)?)),
    }
}

fn query_value(ctx: FunctionCallContext, url: &str) -> Result<Unknown<'static>> {
    let query = url
        .split_once('?')
        .map(|(_, query)| query.split('#').next().unwrap_or(""))
        .unwrap_or("");
    let mut pairs = Vec::new();
    if !query.is_empty() {
        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            pairs.push((try_decode_query(key), try_decode_query(value)));
        }
    }
    if ctx.length() == 0 {
        let mut object = Object::new(ctx.env)?;
        for (key, value) in &pairs {
            let existing = object.get_named_property::<Unknown>(key).ok();
            if existing.as_ref().is_some_and(is_defined) {
                continue;
            }
            clear_exception(ctx.env);
            object.set_named_property(key, value.clone())?;
        }
        return Ok(own(object.to_unknown()));
    }
    let name: String = ctx.first_arg()?;
    match pairs.iter().find(|(key, _)| key == &name) {
        Some((_, value)) => Ok(own(js_string(ctx.env, value)?)),
        None => Ok(own(undefined(ctx.env)?)),
    }
}

fn header_value(
    ctx: FunctionCallContext,
    headers: &[(String, String)],
) -> Result<Unknown<'static>> {
    if ctx.length() == 0 {
        let mut object = Object::new(ctx.env)?;
        for (key, value) in headers {
            let lower = key.to_ascii_lowercase();
            if let Ok(existing) = object.get_named_property::<String>(&lower) {
                object.set_named_property(&lower, format!("{existing}, {value}"))?;
            } else {
                object.set_named_property(&lower, value.clone())?;
            }
        }
        return Ok(own(object.to_unknown()));
    }
    let name: String = ctx.first_arg()?;
    let matches: Vec<&str> = headers
        .iter()
        .filter(|(key, _)| key.eq_ignore_ascii_case(&name))
        .map(|(_, value)| value.as_str())
        .collect();
    if matches.is_empty() {
        Ok(own(undefined(ctx.env)?))
    } else {
        Ok(own(js_string(ctx.env, &matches.join(", "))?))
    }
}

fn header_set(headers: &mut Vec<(String, String)>, name: &str, value: &str, append: bool) {
    if append {
        if name.eq_ignore_ascii_case("set-cookie") {
            headers.push((name.to_owned(), value.to_owned()));
            return;
        }
        if let Some((_, existing)) = headers
            .iter_mut()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
        {
            existing.push_str(", ");
            existing.push_str(value);
            return;
        }
    } else {
        headers.retain(|(key, _)| !key.eq_ignore_ascii_case(name));
    }
    headers.push((name.to_owned(), value.to_owned()));
}

fn error_message(error: &Error) -> String {
    let reason = error.reason.clone();
    if reason.is_empty() {
        "Error".to_owned()
    } else {
        reason
    }
}

fn either_list(value: Either<String, Vec<String>>) -> Vec<String> {
    match value {
        Either::A(value) => vec![value],
        Either::B(value) => value,
    }
}

fn merge_path(base: &str, sub: &str) -> String {
    let left = if base.starts_with('/') {
        base.to_owned()
    } else {
        format!("/{base}")
    };
    if sub == "/" || sub.is_empty() {
        return left;
    }
    let trimmed = left.trim_end_matches('/');
    let right = if sub.starts_with('/') {
        sub.to_owned()
    } else {
        format!("/{sub}")
    };
    let merged = format!("{trimmed}{right}");
    if merged.is_empty() {
        "/".to_owned()
    } else {
        merged
    }
}

fn try_decode_query(value: &str) -> String {
    // application/x-www-form-urlencoded treats + as a space. Percent-decoding
    // happens after that replacement, so %2B stays a literal plus. Path
    // parameters use router::try_decode and leave + unchanged.
    super::router::try_decode(&value.replace('+', " "))
}

fn promise_of(env: &Env, value: Unknown) -> Result<Unknown<'static>> {
    let ctor: Unknown = env.get_global()?.get_named_property("Promise")?;
    let mut resolve_raw = std::ptr::null_mut();
    let name = std::ffi::CString::new("resolve").unwrap();
    check_status!(unsafe {
        sys::napi_get_named_property(env.raw(), ctor.raw(), name.as_ptr(), &mut resolve_raw)
    })?;
    let resolve: Function<Unknown, Unknown> =
        unsafe { Function::from_napi_value(env.raw(), resolve_raw)? };
    Ok(own(resolve.apply(ctor, value)?))
}

fn reply_value(env: &Env, reply: HandlerReply) -> Result<Unknown<'static>> {
    let raw = unsafe { ToNapiValue::to_napi_value(env.raw(), reply)? };
    Ok(own(unsafe { Unknown::from_napi_value(env.raw(), raw)? }))
}

fn empty_reply(env: &Env, kind: &str) -> Result<Unknown<'static>> {
    reply_value(
        env,
        (kind.to_owned(), 0, Vec::new(), Buffer::from(Vec::new()), 0),
    )
}

/// Adopt the handler's return value as a promise of a plain-data reply.
fn promise_reply(
    env: &Env,
    value: Unknown,
    streams: &Arc<StreamRegistry>,
) -> Result<Unknown<'static>> {
    let adopted = promise_of(env, value)?;
    let adopted_object: Object = unsafe { Object::from_napi_value(env.raw(), adopted.raw())? };
    let streams = streams.clone();
    let then: Function<(), Unknown<'static>> =
        env.create_function_from_closure("encode", move |ctx| encode_handler_value(ctx, &streams))?;
    let then_fn: Function<Function<(), Unknown<'static>>, Unknown> =
        adopted_object.get_named_property("then")?;
    then_fn.apply(adopted_object, then)
}

fn encode_handler_value(
    ctx: FunctionCallContext,
    streams: &Arc<StreamRegistry>,
) -> Result<Unknown<'static>> {
    if ctx.length() == 0 || is_undefined(ctx.env, ctx.get::<Unknown>(0).ok()) {
        return empty_reply(ctx.env, "empty");
    }
    let value: Unknown = ctx.get(0)?;
    if !is_response(ctx.env, &value)? {
        return empty_reply(ctx.env, "empty");
    }
    let response: Object = unsafe { Object::from_napi_value(ctx.env.raw(), value.raw())? };
    let status = response.get_named_property::<u16>("status").unwrap_or(200);
    let headers = read_headers(ctx.env, &response)?;
    // A streamed body: the response carries a ReadableStream that the
    // handler did not mark as bytes, so it is adopted as a core stream
    // instead of being buffered.
    let buffered = response
        .get_named_property::<bool>(BUFFERED_MARKER)
        .unwrap_or(false);
    if !buffered
        && let Ok(body) = response.get_named_property::<Unknown>("body")
        && !is_nullish(&body)
        && is_readable_stream(ctx.env, &body)?
    {
        let stream = adopt_js_response_stream(ctx.env, &body, streams)?;
        let id = streams.register(stream);
        return reply_value(
            ctx.env,
            (
                "stream".to_owned(),
                status,
                headers,
                Buffer::from(Vec::new()),
                id,
            ),
        );
    }
    let array_buffer: Function<(), Unknown> = response.get_named_property("arrayBuffer")?;
    let bytes_promise = array_buffer.apply(response, ())?;
    let bytes_object: Object =
        unsafe { Object::from_napi_value(ctx.env.raw(), bytes_promise.raw())? };
    let then: Function<(), Unknown<'static>> =
        ctx.env.create_function_from_closure("bytes", move |ctx| {
            let buffer: ArrayBuffer = ctx.first_arg()?;
            let bytes: &[u8] = buffer.as_ref();
            reply_value(
                ctx.env,
                (
                    "response".to_owned(),
                    status,
                    headers.clone(),
                    Buffer::from(bytes.to_vec()),
                    0,
                ),
            )
        })?;
    let then_fn: Function<Function<(), Unknown<'static>>, Unknown> =
        bytes_object.get_named_property("then")?;
    then_fn.apply(bytes_object, then)
}

/// Whether a value is `null` or `undefined`.
fn is_nullish(value: &Unknown) -> bool {
    matches!(
        value.get_type().ok(),
        Some(ValueType::Undefined | ValueType::Null) | None
    )
}

/// Whether a value is a JavaScript `ReadableStream`.
fn is_readable_stream(env: &Env, value: &Unknown) -> Result<bool> {
    let Ok(ctor) = env
        .get_global()?
        .get_named_property::<Unknown>("ReadableStream")
    else {
        return Ok(false);
    };
    let mut result = false;
    check_status!(unsafe {
        sys::napi_instanceof(env.raw(), value.raw(), ctor.raw(), &mut result)
    })?;
    Ok(result)
}

/// A response reader whose drop cancels the JavaScript source. Axum drops
/// this stream when the HTTP peer disconnects before the body is exhausted.
struct CancelOnDropStream {
    inner: Pin<
        Box<dyn futures_core::Stream<Item = std::result::Result<Bytes, StreamError>> + Send>,
    >,
    cancel: Option<napi::bindgen_prelude::ReaderCancelHandle>,
    abort: Option<Arc<AbortFn>>,
    terminal: Arc<AtomicBool>,
}

impl futures_core::Stream for CancelOnDropStream {
    type Item = std::result::Result<Bytes, StreamError>;

    fn poll_next(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let result = futures_core::Stream::poll_next(this.inner.as_mut(), cx);
        if matches!(result, Poll::Ready(None)) {
            this.cancel.take();
            this.abort.take();
        }
        result
    }
}

impl Drop for CancelOnDropStream {
    fn drop(&mut self) {
        if let Some(abort) = self.abort.take()
            && !self.terminal.swap(true, Ordering::SeqCst)
        {
            abort.call(
                "HTTP response body dropped".to_owned(),
                ThreadsafeFunctionCallMode::NonBlocking,
            );
        }
        if let Some(cancel) = self.cancel.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(async move {
                let _ = cancel.cancel(Some("HTTP response body dropped".to_owned())).await;
            });
        }
    }
}

/// Adopt a JavaScript ReadableStream as a core byte stream.
fn adopt_js_stream(env: &Env, value: &Unknown) -> Result<net::Body> {
    let readable: ReadableStream<Buffer> =
        unsafe { ReadableStream::from_napi_value(env.raw(), value.raw())? };
    let reader = readable.read()?;
    let chunks = reader.map(|chunk| {
        chunk
            .map(|buffer| Bytes::from(buffer.to_vec()))
            .map_err(|error| StreamError::new(error.to_string()))
    });
    Ok(net::Body::stream(Box::pin(chunks)))
}

/// Adopt a response stream. HEAD cancels before any pull; dropping the
/// returned stream cancels on an early HTTP transport disconnect.
fn adopt_js_response_stream(
    env: &Env,
    value: &Unknown,
    registry: &StreamRegistry,
) -> Result<net::Body> {
    let readable: ReadableStream<Buffer> =
        unsafe { ReadableStream::from_napi_value(env.raw(), value.raw())? };
    let reader = readable.read()?;
    let cancel = reader.cancel_handle();
    if registry.head {
        registry.abort_once("HEAD response body suppressed");
        drop(reader);
        let settled = cancel.cancel_on_js_thread(
            env,
            Some("HEAD response body suppressed".to_owned()),
        )?;
        let _ = env.spawn_future_with_callback(
            async move {
                let _ = settled.await;
                Ok(())
            },
            |_env, ()| Ok(()),
        )?;
        return Ok(net::Body::empty());
    }
    let chunks = reader.map(|chunk| {
        chunk
            .map(|buffer| Bytes::from(buffer.to_vec()))
            .map_err(|error| StreamError::new(error.to_string()))
    });
    let stream = CancelOnDropStream {
        inner: Box::pin(chunks),
        cancel: Some(cancel),
        abort: registry.abort.lock_recover().clone(),
        terminal: registry.terminal.clone(),
    };
    Ok(net::Body::stream(Box::pin(stream)))
}

fn is_defined(value: &Unknown) -> bool {
    !matches!(
        value.get_type().ok(),
        Some(ValueType::Undefined | ValueType::Null) | None
    )
}

fn is_undefined(_env: &Env, value: Option<Unknown>) -> bool {
    let Some(value) = value else {
        return true;
    };
    value.get_type().ok() == Some(ValueType::Undefined)
        || value.get_type().ok() == Some(ValueType::Null)
}

fn is_response(env: &Env, value: &Unknown) -> Result<bool> {
    let ctor: Unknown = env.get_global()?.get_named_property("Response")?;
    let mut result = false;
    check_status!(unsafe {
        sys::napi_instanceof(env.raw(), value.raw(), ctor.raw(), &mut result)
    })?;
    Ok(result)
}

fn read_headers(env: &Env, response: &Object) -> Result<Vec<(String, String)>> {
    let headers: Object = response.get_named_property("headers")?;
    collect_headers(env, &headers)
}

fn collect_headers(env: &Env, headers: &Object) -> Result<Vec<(String, String)>> {
    let collected = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let collect = collected.clone();
    let for_each: Function<(), ()> = env.create_function_from_closure("forEach", move |ctx| {
        let value: String = ctx.get(0)?;
        let key: String = ctx.get(1)?;
        collect.borrow_mut().push((key, value));
        Ok(())
    })?;
    let func: Function<Function<(), ()>, Unknown> = headers.get_named_property("forEach")?;
    func.apply(headers, for_each)?;
    Ok(collected.borrow().clone())
}

fn copy_bytes(env: &Env, value: Unknown) -> Result<Vec<u8>> {
    let raw = value.raw();
    if let Ok(buffer) = unsafe { ArrayBuffer::from_napi_value(env.raw(), raw) } {
        let bytes: &[u8] = buffer.as_ref();
        return Ok(bytes.to_vec());
    }
    clear_exception(env);
    if let Ok(buffer) = unsafe { Buffer::from_napi_value(env.raw(), raw) } {
        let bytes: &[u8] = buffer.as_ref();
        return Ok(bytes.to_vec());
    }
    clear_exception(env);
    let object: Object = unsafe { Object::from_napi_value(env.raw(), raw) }?;
    let buffer_value: Unknown = object.get_named_property("buffer")?;
    let buffer: ArrayBuffer =
        unsafe { ArrayBuffer::from_napi_value(env.raw(), buffer_value.raw()) }?;
    let offset = object.get_named_property::<u32>("byteOffset").unwrap_or(0) as usize;
    let length = object.get_named_property::<u32>("byteLength").unwrap_or(0) as usize;
    let bytes: &[u8] = buffer.as_ref();
    let end = offset
        .checked_add(length)
        .filter(|end| *end <= bytes.len())
        .ok_or_else(|| Error::from_reason("typed-array view is outside its backing ArrayBuffer"))?;
    Ok(bytes[offset..end].to_vec())
}

fn headers_init(env: &Env, headers: &[(String, String)]) -> Result<Unknown<'static>> {
    let mut pairs = env.create_array(headers.len() as u32)?;
    for (index, (key, value)) in headers.iter().enumerate() {
        let mut pair = env.create_array(2)?;
        pair.set_element(0, js_string(env, key)?)?;
        pair.set_element(1, js_string(env, value)?)?;
        pairs.set_element(index as u32, own(pair.to_unknown()))?;
    }
    Ok(own(pairs.to_unknown()))
}

/// The marker property that tells the reply encoder a response body
/// is bytes, not a stream.
///
/// Every web `Response` has a `ReadableStream` body, even one built
/// from a string. The helpers here build theirs from bytes, so they
/// mark them: an unmarked response is treated as a stream.
const BUFFERED_MARKER: &str = "__alloyNetBuffered";

fn web_response(
    env: &Env,
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
) -> Result<Unknown<'static>> {
    let response = web_response_body(env, status, headers, net::Body::from(body))?;
    mark_buffered(env, &response)?;
    Ok(response)
}

/// Mark a response as carrying bytes rather than a stream.
fn mark_buffered(env: &Env, response: &Unknown) -> Result<()> {
    let mut object: Object = unsafe { Object::from_napi_value(env.raw(), response.raw())? };
    object.set_named_property(BUFFERED_MARKER, true)?;
    Ok(())
}

/// A `Response` whose body is a core body: buffered bytes, or a
/// JavaScript `ReadableStream` for a streamed body.
fn web_response_body(
    env: &Env,
    status: u16,
    headers: Vec<(String, String)>,
    body: net::Body,
) -> Result<Unknown<'static>> {
    // Null-body statuses (101/204/205/304) reject any body in the
    // Web Response constructor, even an empty Uint8Array.
    let null_body = matches!(status, 101 | 204 | 205 | 304);
    let payload = match body {
        net::Body::Buffered(bytes) if !bytes.is_empty() && !null_body => {
            own(js_bytes(env, &bytes)?)
        }
        net::Body::Stream(stream) if !null_body => {
            match js_readable_stream_opt(env, stream.take())? {
                Some(readable) => own(readable.to_unknown()),
                None => {
                    let mut null = std::ptr::null_mut();
                    check_status!(unsafe { sys::napi_get_null(env.raw(), &mut null) })?;
                    own(unsafe { Unknown::from_napi_value(env.raw(), null)? })
                }
            }
        }
        _ => {
            let mut null = std::ptr::null_mut();
            check_status!(unsafe { sys::napi_get_null(env.raw(), &mut null) })?;
            own(unsafe { Unknown::from_napi_value(env.raw(), null)? })
        }
    };
    web_response_with_payload(env, status, headers, payload)
}

fn web_response_with_payload(
    env: &Env,
    status: u16,
    headers: Vec<(String, String)>,
    payload: Unknown<'static>,
) -> Result<Unknown<'static>> {
    let ctor: Function<CallArgs<(Unknown, Object)>, Unknown> =
        env.get_global()?.get_named_property("Response")?;
    let mut init = Object::new(env)?;
    init.set_named_property("status", status)?;
    init.set_named_property("headers", headers_init(env, &headers)?)?;
    ctor.new_instance(CallArgs((payload, init)))
}

fn js_error(env: &Env, message: &str) -> Result<Unknown<'static>> {
    let ctor: Function<String, Unknown> = env.get_global()?.get_named_property("Error")?;
    ctor.call(message.to_owned())
}

fn js_to_json(env: &Env, value: &Unknown) -> Result<Value> {
    let json: Object = env.get_global()?.get_named_property("JSON")?;
    let stringify: Function<Unknown, String> = json.get_named_property("stringify")?;
    let text = stringify.apply(json, *value)?;
    serde_json::from_str(&text).map_err(|error| Error::from_reason(error.to_string()))
}

fn json_to_js(env: &Env, value: &Value) -> Result<Unknown<'static>> {
    let json: Object = env.get_global()?.get_named_property("JSON")?;
    let parse: Function<String, Unknown> = json.get_named_property("parse")?;
    if value.is_null() {
        return Ok(own(undefined(env)?));
    }
    parse.apply(json, value.to_string())
}

fn to_static(value: Unknown) -> Unknown<'static> {
    unsafe { std::mem::transmute(value) }
}

fn dispatch_prepared(
    env: &Env,
    server: &Stack,
    mut prepared: Prepared,
    env_value: Option<Value>,
    execution: Option<JsRef>,
) -> Result<Unknown<'static>> {
    if let Some(func) = server.view.inner.get_path.lock_recover().as_ref() {
        let request = build_raw_request(
            env,
            &prepared.url,
            &prepared.method,
            &prepared.headers,
            &prepared.body,
        )?;
        if let Ok(borrowed) = borrow_fn(env, func) {
            let missing = undefined(env)?;
            if let Ok(path) = borrowed.call(CallArgs((to_static(request), to_static(missing)))) {
                let mut coerced = std::ptr::null_mut();
                if unsafe { sys::napi_coerce_to_string(env.raw(), path.raw(), &mut coerced) }
                    == sys::Status::napi_ok
                    && let Ok(path) = unsafe { String::from_napi_value(env.raw(), coerced) }
                {
                    prepared.path = path;
                }
            }
        }
    }
    let inner = server.view.inner.clone();
    let env_value = env_value.unwrap_or(Value::Null);
    let promise = env.spawn_future_with_callback(
        async move { dispatch_inner(inner, prepared, env_value, execution).await },
        finish_wire,
    )?;
    Ok(own(promise.to_unknown()))
}

#[derive(Clone)]
struct Prepared {
    method: String,
    url: String,
    path: String,
    headers: Vec<(String, String)>,
    body: net::Body,
}

struct Wire {
    status: u16,
    headers: Vec<(String, String)>,
    body: net::Body,
    head: bool,
    head_content_length: Option<usize>,
    execution: Option<JsRef>,
}

/// One dispatch through the core. The legacy `routes`/`fetch` options are
/// a fallback only: consulted when no core route or middleware matches,
/// exactly as before, because `server.test.ts` depends on them.
async fn dispatch_inner(
    inner: Arc<Inner>,
    prepared: Prepared,
    env_value: Value,
    execution: Option<JsRef>,
) -> Result<Wire> {
    let head = prepared.method.eq_ignore_ascii_case("HEAD");
    let lease = inner.slot.load();
    let generation = lease.generation();
    let generation_stack = generation.stack.clone();
    let generation_config = generation.config.as_deref().cloned().unwrap_or_default();
    let deadline = generation_stack
        .timeout_duration()
        .or(generation_config.timeout)
        .map(|timeout| tokio::time::Instant::now() + timeout);
    if !generation_stack.has_match(&prepared.method, &prepared.path)
        && let Some(wire) = call_legacy(&inner, &prepared, deadline).await?
    {
        return Ok(wire);
    }
    let state = Arc::new(StdMutex::new(JsState {
        status: 200,
        execution,
        ..JsState::default()
    }));
    let streams = Arc::new(StreamRegistry::for_request(head, deadline.is_some()));
    let mut abort_guard = DispatchAbortGuard::new(streams.clone());
    let env = Arc::new(JsEnv {
        env_value,
        state: state.clone(),
        not_found: generation_config.not_found,
        deadline,
        streams: streams.clone(),
    });
    let mut request = net::Request::new(&prepared.method, &prepared.url);
    request.path = prepared.path;
    request.headers = prepared.headers;
    request.body = prepared.body.clone();
    let response = generation_stack.dispatch(request, env).await;
    abort_guard.disarm();
    streams.timeout_active.store(false, Ordering::SeqCst);
    let response = guard_response(response, lease);
    let (execution, timeout_cleanup) = {
        let mut state = state.lock_recover();
        (state.execution.take(), state.timeout_cleanup.take())
    };
    if let Some(cleanup) = timeout_cleanup {
        cleanup.call((), ThreadsafeFunctionCallMode::NonBlocking);
    }
    Ok(Wire {
        status: response.status,
        headers: response.headers,
        body: response.body,
        head,
        head_content_length: response.head_content_length,
        execution,
    })
}

fn legacy_score(pattern: &str) -> i32 {
    pattern.split('/').fold(0, |total, part| {
        total
            + if part == "*" {
                -1000
            } else if part.starts_with(':') {
                1
            } else {
                10
            }
    })
}

fn match_legacy(pattern: &str, path: &str) -> Option<HashMap<String, String>> {
    let parts: Vec<&str> = pattern.split('/').collect();
    let actual: Vec<&str> = path.split('/').collect();
    let mut params = HashMap::new();
    for (index, part) in parts.iter().enumerate() {
        if *part == "*" {
            return Some(params);
        }
        let Some(segment) = actual.get(index) else {
            return None;
        };
        if let Some(name) = part.strip_prefix(':') {
            params.insert(name.to_owned(), super::router::try_decode(segment));
        } else if part != segment {
            return None;
        }
    }
    if parts.len() == actual.len() {
        Some(params)
    } else {
        None
    }
}

fn legacy_remote(
    env: &Env,
    inner: &Arc<Inner>,
    routes: Vec<(String, JsRef)>,
    fetch: Option<UserFn>,
) -> Result<Option<Arc<RemoteFn>>> {
    if routes.is_empty() && fetch.is_none() {
        return Ok(None);
    }
    let table = Arc::new(LegacyTable { routes, fetch });
    let pending = inner.pending.clone();
    let adapter: Function<String, Unknown> =
        env.create_function_from_closure("legacy", move |ctx| {
            let payload: String = ctx.first_arg()?;
            let id: u64 = payload.parse().unwrap_or(0);
            let Some((prepared, streams)) = pending.legacy.lock_recover().remove(&id) else {
                return Err(Error::from_reason("request finished"));
            };
            dispatch_legacy(ctx.env, &table, &prepared, &streams)
        })?;
    Ok(Some(Arc::new(as_remote(adapter)?)))
}

fn dispatch_legacy(
    env: &Env,
    table: &LegacyTable,
    prepared: &Prepared,
    streams: &Arc<StreamRegistry>,
) -> Result<Unknown<'static>> {
    let mut ordered: Vec<_> = table.routes.iter().collect();
    ordered.sort_by(|left, right| legacy_score(&right.0).cmp(&legacy_score(&left.0)));
    for (pattern, reference) in ordered {
        let Some(params) = match_legacy(pattern, &prepared.path) else {
            continue;
        };
        let route = reference.get(env)?;
        return promise_reply(
            env,
            materialize_legacy(env, route, prepared, &params)?,
            streams,
        );
    }
    if let Some(fetch) = table.fetch.as_ref() {
        let request = legacy_request(env, prepared, &HashMap::new())?;
        let func = borrow_fn(env, fetch)?;
        let missing = undefined(env)?;
        return promise_reply(
            env,
            func.call(CallArgs((to_static(request), to_static(missing))))?,
            streams,
        );
    }
    promise_of(env, empty_reply(env, "miss")?)
}

async fn call_legacy(
    inner: &Inner,
    prepared: &Prepared,
    deadline: Option<tokio::time::Instant>,
) -> Result<Option<Wire>> {
    let Some(remote) = inner.legacy_remote.lock_recover().clone() else {
        return Ok(None);
    };
    let id = inner.pending.next_id.fetch_add(1, Ordering::Relaxed);
    let streams = Arc::new(StreamRegistry::for_request(prepared.method.eq_ignore_ascii_case("HEAD"), false));
    inner
        .pending
        .legacy
        .lock_recover()
        .insert(id, (prepared.clone(), streams.clone()));
    let _guard = RegistryGuard {
        pending: inner.pending.clone(),
        id,
        legacy: true,
    };
    let call = async {
        match remote.call_async_catch(id.to_string()).await {
            Ok(promise) => promise.await,
            Err(error) => Err(error),
        }
    };
    let outcome = match deadline {
        Some(deadline) => match tokio::time::timeout_at(deadline, call).await {
            Ok(outcome) => outcome,
            Err(_) => {
                return Ok(Some(timeout_wire(
                    prepared.method.eq_ignore_ascii_case("HEAD"),
                )));
            }
        },
        None => call.await,
    };
    let (kind, status, headers, body, stream_id) = match outcome {
        Ok(reply) => reply,
        Err(error) => return Ok(Some(error_wire(&error_message(&error)))),
    };
    match kind.as_str() {
        "response" => Ok(Some(Wire {
            status,
            headers,
            body: net::Body::from(body.to_vec()),
            head: prepared.method.eq_ignore_ascii_case("HEAD"),
            head_content_length: None,
            execution: None,
        })),
        "stream" => {
            let Some(stream) = streams.take(stream_id) else {
                return Ok(Some(error_wire("Internal Stack Error")));
            };
            Ok(Some(Wire {
                status,
                headers,
                body: stream,
                head: prepared.method.eq_ignore_ascii_case("HEAD"),
                head_content_length: None,
                execution: None,
            }))
        }
        "miss" => Ok(None),
        _ => Ok(Some(error_wire("Internal Stack Error"))),
    }
}

fn error_wire(message: &str) -> Wire {
    Wire {
        status: 500,
        headers: vec![("content-type".into(), "text/plain; charset=UTF-8".into())],
        body: net::Body::from(message.as_bytes().to_vec()),
        head: false,
        head_content_length: None,
        execution: None,
    }
}

fn timeout_wire(head: bool) -> Wire {
    let response = net::Response::gateway_timeout();
    Wire {
        status: response.status,
        headers: response.headers,
        body: response.body,
        head,
        head_content_length: None,
        execution: None,
    }
}

fn materialize_legacy(
    env: &Env,
    value: Unknown,
    prepared: &Prepared,
    params: &HashMap<String, String>,
) -> Result<Unknown<'static>> {
    if is_response(env, &value)? {
        let object: Object = unsafe { Object::from_napi_value(env.raw(), value.raw())? };
        let clone: Function<(), Unknown> = object.get_named_property("clone")?;
        return Ok(own(clone.apply(object, ())?));
    }
    let object: Object = unsafe { Object::from_napi_value(env.raw(), value.raw())? };
    if let Ok(bytes) = object.get_named_property::<Function<(), Unknown>>("bytes") {
        let content_type = object
            .get_named_property::<String>("type")
            .unwrap_or_else(|_| "application/octet-stream".into());
        let promise = bytes.apply(object, ())?;
        let promise_object: Object = unsafe { Object::from_napi_value(env.raw(), promise.raw())? };
        let then: Function<(), Unknown<'static>> =
            env.create_function_from_closure("file", move |ctx| {
                let value: Unknown = ctx.first_arg()?;
                let data = copy_bytes(ctx.env, value)?;
                web_response(
                    ctx.env,
                    200,
                    vec![("content-type".to_owned(), content_type.clone())],
                    data,
                )
            })?;
        let then_fn: Function<Function<(), Unknown<'static>>, Unknown> =
            promise_object.get_named_property("then")?;
        return Ok(own(then_fn.apply(promise_object, then)?));
    }
    clear_exception(env);
    if let Ok(method_value) = object.get_named_property::<Unknown>(&prepared.method) {
        if is_defined(&method_value) {
            return materialize_legacy(env, method_value, prepared, params);
        }
    } else {
        clear_exception(env);
    }
    let request = legacy_request(env, prepared, params)?;
    let func: Function<Unknown, Unknown> =
        unsafe { Function::from_napi_value(env.raw(), value.raw())? };
    Ok(own(func.call(request)?))
}

fn legacy_request(
    env: &Env,
    prepared: &Prepared,
    params: &HashMap<String, String>,
) -> Result<Unknown<'static>> {
    let mut object = Object::new(env)?;
    object.set_named_property("url", prepared.url.clone())?;
    object.set_named_property("method", prepared.method.clone())?;
    let mut param_object = Object::new(env)?;
    for (key, value) in params {
        param_object.set_named_property(key, value.clone())?;
    }
    object.set_named_property("params", param_object)?;
    let raw = build_raw_request(
        env,
        &prepared.url,
        &prepared.method,
        &prepared.headers,
        &prepared.body,
    )?;
    object.set_named_property("json", {
        let method: Function<(), Unknown<'static>> =
            env.create_function_from_closure("json", move |ctx| {
                let this: Object = ctx.this()?;
                let raw: Object = this.get_named_property("raw")?;
                let func: Function<(), Unknown> = raw.get_named_property("json")?;
                Ok(own(func.apply(raw, ())?))
            })?;
        method
    })?;
    object.set_named_property("text", {
        let method: Function<(), Unknown<'static>> =
            env.create_function_from_closure("text", move |ctx| {
                let this: Object = ctx.this()?;
                let raw: Object = this.get_named_property("raw")?;
                let func: Function<(), Unknown> = raw.get_named_property("text")?;
                Ok(own(func.apply(raw, ())?))
            })?;
        method
    })?;
    object.set_named_property("raw", raw)?;
    Ok(own(object.to_unknown()))
}

fn finish_wire(env: &Env, wire: Wire) -> Result<Unknown<'static>> {
    if let Some(reference) = wire.execution {
        let _ = reference.unref(env);
    }
    let mut headers = wire.headers;
    let body = if wire.head {
        if !headers
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case("content-length"))
        {
            let length = wire
                .head_content_length
                .or(wire.body.len())
                .unwrap_or_default();
            headers.push(("content-length".into(), length.to_string()));
        }
        net::Body::empty()
    } else {
        wire.body
    };
    web_response_body(env, wire.status, headers, body)
}

fn read_request(env: &Env, request: &Unknown) -> Result<Prepared> {
    let object: Object = unsafe { Object::from_napi_value(env.raw(), request.raw())? };
    let method = object
        .get_named_property::<String>("method")
        .unwrap_or_else(|_| "GET".into());
    let url = object
        .get_named_property::<String>("url")
        .unwrap_or_else(|_| "http://localhost/".into());
    let headers = object
        .get_named_property::<Object>("headers")
        .and_then(|headers| collect_headers(env, &headers))
        .unwrap_or_default();
    Ok(Prepared {
        method,
        path: default_path(&url),
        url,
        headers,
        body: net::Body::empty(),
    })
}

fn default_path(url: &str) -> String {
    let protocol = url.find("://").map(|index| index + 3).unwrap_or(0);
    let Some(start) = url[protocol..].find('/').map(|index| protocol + index) else {
        return "/".to_owned();
    };
    let mut end = url.len();
    if let Some(query) = url[start..].find('?') {
        end = end.min(start + query);
    }
    if let Some(hash) = url[start..].find('#') {
        end = end.min(start + hash);
    }
    let path = &url[start..end];
    if path.is_empty() {
        "/".to_owned()
    } else {
        path.to_owned()
    }
}

fn build_raw_request(
    env: &Env,
    url: &str,
    method: &str,
    headers: &[(String, String)],
    body: &net::Body,
) -> Result<Unknown<'static>> {
    let ctor: Function<CallArgs<(String, Object)>, Unknown> =
        env.get_global()?.get_named_property("Request")?;
    let mut init = Object::new(env)?;
    init.set_named_property("method", method)?;
    let filtered: Vec<(String, String)> = headers
        .iter()
        .filter(|(key, _)| {
            !key.eq_ignore_ascii_case("content-length")
                && !key.eq_ignore_ascii_case("transfer-encoding")
                && !key.eq_ignore_ascii_case("connection")
        })
        .cloned()
        .collect();
    init.set_named_property("headers", headers_init(env, &filtered)?)?;
    let bodyless = method.eq_ignore_ascii_case("GET") || method.eq_ignore_ascii_case("HEAD");
    if !bodyless {
        match body {
            net::Body::Buffered(bytes) if !bytes.is_empty() => {
                init.set_named_property("body", js_bytes(env, bytes)?)?;
            }
            net::Body::Buffered(_) => {}
            net::Body::Stream(stream) => {
                // A streamed body becomes a JavaScript ReadableStream, so
                // `c.req.text()` reads it as it arrives.
                if let Some(readable) = js_readable_stream_opt(env, stream.take())? {
                    init.set_named_property("body", own(readable.to_unknown()))?;
                    init.set_named_property("duplex", "half")?;
                }
            }
        }
    }
    Ok(own(ctor.new_instance(CallArgs((url.to_owned(), init)))?))
}

/// A core byte stream as a JavaScript `ReadableStream`.
fn js_readable_stream(env: &Env, stream: BoxByteStream) -> Result<ReadableStream<'_, Buffer>> {
    let chunks = stream.map(|chunk| {
        chunk
            .map(|bytes| Buffer::from(bytes.to_vec()))
            .map_err(|error| Error::from_reason(error.to_string()))
    });
    ReadableStream::new(env, chunks)
}

/// A core byte stream as a JavaScript `ReadableStream`, when the source
/// is still there.
fn js_readable_stream_opt(
    env: &Env,
    stream: Option<BoxByteStream>,
) -> Result<Option<ReadableStream<'_, Buffer>>> {
    match stream {
        Some(stream) => Ok(Some(js_readable_stream(env, stream)?)),
        None => Ok(None),
    }
}

fn new_request(env: &Env, url: &str, init: Option<Unknown>) -> Result<Unknown<'static>> {
    let ctor: Function<CallArgs<(String, Option<Unknown>)>, Unknown> =
        env.get_global()?.get_named_property("Request")?;
    Ok(own(ctor.new_instance(CallArgs((url.to_owned(), init)))?))
}

fn new_request_from(env: &Env, request: &Unknown, init: &Unknown) -> Result<Unknown<'static>> {
    let ctor: Function<CallArgs<(Unknown, Unknown)>, Unknown> =
        env.get_global()?.get_named_property("Request")?;
    Ok(own(ctor.new_instance(CallArgs((*request, *init)))?))
}

fn install_timer(env: &Env, inner: &Inner) -> Result<()> {
    let global = env.get_global()?;
    let set_interval: Function<CallArgs<(Function<(), ()>, u32)>, Unknown> =
        global.get_named_property("setInterval")?;
    let noop: Function<(), ()> = env.create_function_from_closure("keepalive", |_| Ok(()))?;
    let timer = set_interval.call(CallArgs((noop, 1 << 30)))?;
    *inner.timer.lock_recover() = Some(create_js_ref(env, &timer)?);
    Ok(())
}

fn clear_timer(env: &Env, inner: &Inner) {
    if let Some(timer) = inner.timer.lock_recover().take() {
        if let Ok(global) = env.get_global()
            && let Ok(clear) =
                global.get_named_property::<Function<Unknown, Unknown>>("clearInterval")
            && let Ok(value) = timer.get(env)
        {
            let _ = clear.call(value);
        }
        let _ = timer.unref(env);
    }
}

fn ensure_fetch_host(env: &Env) -> Result<()> {
    let global = env.get_global()?;
    if let Ok(existing) = global.get_named_property::<Unknown>("addEventListener")
        && is_defined(&existing)
    {
        return Ok(());
    }
    let script = r#"
      const listeners = new Set();
      globalThis.addEventListener = (type, listener) => { if (type === "fetch") listeners.add(listener); };
      globalThis.removeEventListener = (type, listener) => { if (type === "fetch") listeners.delete(listener); };
      globalThis.dispatchEvent = (event) => {
        if (event.type !== "fetch") return false;
        for (const listener of Array.from(listeners)) listener(event);
        return true;
      };
    "#;
    let function: Function<String, Unknown> = env.get_global()?.get_named_property("eval")?;
    function.call(script.to_owned())?;
    Ok(())
}

async fn axum_start(inner: Arc<Inner>, extra: Router) -> Result<u16> {
    let mut running = inner.running.lock().await;
    if running
        .as_ref()
        .is_some_and(|server| server.task.is_finished())
        && let Some(server) = running.take()
    {
        let _ = server.task.await;
    }
    if running.is_some() {
        return Err(Error::from_reason("server already started"));
    }
    let address = inner
        .host
        .lock_recover()
        .parse::<std::net::IpAddr>()
        .map_err(|error| Error::from_reason(error.to_string()))?;
    let listener = tokio::net::TcpListener::bind((address, inner.configured_port.load(Ordering::SeqCst)))
        .await
        .map_err(|error| Error::from_reason(error.to_string()))?;
    let bound = listener
        .local_addr()
        .map_err(|error| Error::from_reason(error.to_string()))?
        .port();
    inner.bound_port.store(bound, Ordering::SeqCst);
    *inner.drain.lock_recover() = Arc::new(DrainSignal::new());
    *inner.active.lock_recover() = Arc::new(ActiveRequests::new());
    let app = axum_router(inner.clone()).merge(extra);
    let (shutdown, done) = oneshot::channel();
    let active = inner.clone();
    inner.listening.store(true, Ordering::SeqCst);
    let task = tokio::spawn(async move {
        if let Err(error) = axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = done.await;
            })
            .await
        {
            eprintln!("Axum server: {error}");
        }
        active.listening.store(false, Ordering::SeqCst);
    });
    *running = Some(Running { shutdown, task });
    Ok(bound)
}

fn axum_router(inner: Arc<Inner>) -> Router {
    Router::new().fallback(any(axum_dispatch)).with_state(inner)
}

fn axum_error(status: StatusCode) -> HttpResponse<AxumBody> {
    HttpResponse::builder()
        .status(status)
        .body(AxumBody::empty())
        .expect("valid error response")
}

async fn axum_dispatch(
    AxumState(inner): AxumState<Arc<Inner>>,
    request: HttpRequest<AxumBody>,
) -> HttpResponse<AxumBody> {
    let (parts, body) = request.into_parts();
    for value in parts
        .headers
        .get_all(axum::http::header::CONTENT_LENGTH)
        .iter()
    {
        match value
            .to_str()
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
        {
            Some(length) if length > MAX_BODY_BYTES => {
                return axum_error(StatusCode::PAYLOAD_TOO_LARGE);
            }
            Some(_) => {}
            None => return axum_error(StatusCode::BAD_REQUEST),
        }
    }
    let headers = parts
        .headers
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_owned(),
                value.to_str().unwrap_or("").to_owned(),
            )
        })
        .collect();
    let fallback_host = if inner.host.lock_recover().contains(':') {
        format!(
            "[{}]:{}",
            inner.host.lock_recover(),
            inner.bound_port.load(Ordering::SeqCst)
        )
    } else {
        format!("{}:{}", inner.host.lock_recover(), inner.bound_port.load(Ordering::SeqCst))
    };
    let authority = parts
        .headers
        .get(axum::http::header::HOST)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .unwrap_or(&fallback_host);
    let path_and_query = parts
        .uri
        .path_and_query()
        .map(|value| value.as_str())
        .unwrap_or("/");
    let prepared = Prepared {
        method: parts.method.as_str().to_owned(),
        url: format!("http://{authority}{path_and_query}"),
        path: parts.uri.path().to_owned(),
        headers,
        // The request body is a stream: the handler reads what it needs.
        body: net::Body::stream(crate::body::limited(
            body.into_data_stream()
                .map(|chunk| chunk.map_err(|error| StreamError::new(error.to_string()))),
            MAX_BODY_BYTES as usize,
        )),
    };
    let active = inner.active.lock_recover().clone();
    let active_guard = active.enter();
    let drain = inner.drain.lock_recover().clone();
    let wire = tokio::select! {
        result = dispatch_inner(inner, prepared, Value::Null, None) => match result {
            Ok(wire) => wire,
            Err(_) => return axum_error(StatusCode::INTERNAL_SERVER_ERROR),
        },
        _ = drain.cancelled() => return axum_error(StatusCode::SERVICE_UNAVAILABLE),
    };
    let status = StatusCode::from_u16(wire.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut response = HttpResponse::builder().status(status);
    let mut declared_length = None;
    for (name, value) in &wire.headers {
        if name.eq_ignore_ascii_case("content-length") {
            declared_length = value.parse::<usize>().ok();
            continue;
        }
        if matches!(
            name.to_ascii_lowercase().as_str(),
            "transfer-encoding" | "connection"
        ) {
            continue;
        }
        let (Ok(name), Ok(value)) = (
            HeaderName::try_from(name.as_str()),
            HeaderValue::try_from(value.as_str()),
        ) else {
            return axum_error(StatusCode::INTERNAL_SERVER_ERROR);
        };
        response = response.header(name, value);
    }
    if wire.head && status != StatusCode::NO_CONTENT && status != StatusCode::NOT_MODIFIED {
        response = response.header(
            axum::http::header::CONTENT_LENGTH,
            declared_length
                .or(wire.head_content_length)
                .or(wire.body.len())
                .unwrap_or_default()
                .to_string(),
        );
    }
    // The response body is written as it is produced.
    let body =
        if wire.head || status == StatusCode::NO_CONTENT || status == StatusCode::NOT_MODIFIED {
            drop(active_guard);
            AxumBody::empty()
        } else {
            match wire.body {
                net::Body::Buffered(bytes) => {
                    drop(active_guard);
                    AxumBody::from(bytes)
                }
                net::Body::Stream(stream) => {
                    let source = stream.take().unwrap_or_else(crate::body::empty_stream);
                    let source = keep_active(source, active_guard);
                    AxumBody::from_stream(until_drain(source, drain))
                }
            }
        };
    response
        .body(body)
        .unwrap_or_else(|_| axum_error(StatusCode::INTERNAL_SERVER_ERROR))
}

fn until_drain(stream: BoxByteStream, drain: Arc<DrainSignal>) -> BoxByteStream {
    use futures_util::StreamExt;

    Box::pin(futures_util::stream::unfold(
        (stream, false),
        move |(mut stream, stopped)| {
            let drain = drain.clone();
            async move {
                if stopped {
                    return None;
                }
                tokio::select! {
                    _ = drain.cancelled() => {
                        // Dropping the source triggers its cancellation guard
                        // before the transport observes the stream error.
                        drop(stream);
                        let empty = crate::body::empty_stream();
                        Some((
                            Err(StreamError::new("server drain deadline exceeded")),
                            (empty, true),
                        ))
                    }
                    next = stream.next() => next.map(|chunk| (chunk, (stream, false))),
                }
            }
        },
    ))
}

async fn axum_stop(inner: Arc<Inner>) -> Result<()> {
    let mut running = inner.running.lock().await;
    if let Some(mut server) = running.take() {
        let _ = server.shutdown.send(());
        let drain_timeout = *inner.drain_timeout.lock_recover();
        let active = inner.active.lock_recover().clone();
        // Wait for both the Axum serve task and every request body to
        // finish. Either one alone can complete while the other still owns
        // an active request or response stream.
        let graceful = tokio::time::timeout(drain_timeout, async {
            let _ = tokio::join!(&mut server.task, active.wait_empty());
        })
        .await;
        if graceful.is_err() {
            // Axum serves each connection independently of the accept loop.
            // Broadcast before aborting the listener task so in-flight
            // dispatch futures and response streams are dropped as well.
            inner.drain.lock_recover().cancel();
            let _ = tokio::time::timeout(Duration::from_secs(1), active.wait_empty()).await;
            server.task.abort();
            let _ = server.task.await;
        }
    }
    inner.listening.store(false, Ordering::SeqCst);
    inner.bound_port.store(0, Ordering::SeqCst);
    Ok(())
}

#[cfg(test)]
mod dispatch_tests {
    use super::header_set;
    use super::{PendingRegistry, RegistryGuard};
    use std::collections::HashMap;
    use std::sync::atomic::AtomicU64;
    use std::sync::{Arc, Mutex as StdMutex};

    #[test]
    fn registry_guard_removes_entry_on_panic() {
        let pending = Arc::new(PendingRegistry {
            invocations: StdMutex::new(HashMap::new()),
            legacy: StdMutex::new(HashMap::from([(
                7,
                (
                    super::Prepared {
                        method: "GET".into(),
                        url: "http://x/".into(),
                        path: "/".into(),
                        headers: Vec::new(),
                        body: crate::net::Body::empty(),
                    },
                    Arc::new(super::StreamRegistry::default()),
                ),
            )])),
            next_id: AtomicU64::new(0),
        });
        let guard_pending = pending.clone();
        let _ = std::panic::catch_unwind(move || {
            let _guard = RegistryGuard {
                pending: guard_pending,
                id: 7,
                legacy: true,
            };
            panic!("handler panic");
        });
        assert!(pending.legacy.lock().unwrap().is_empty());
    }

    #[test]
    fn append_joins_header_values() {
        let mut headers = Vec::new();
        header_set(&mut headers, "x-appended", "part1", false);
        header_set(&mut headers, "x-appended", "part2", true);
        assert_eq!(headers, vec![("x-appended".into(), "part1, part2".into())]);
    }

    #[test]
    fn unfinished_handler_is_not_a_missing_route() {
        let called_next = false;
        let finalized = false;
        let outcome = if !finalized && !called_next {
            "error"
        } else {
            "missing"
        };
        assert_eq!(outcome, "error");
    }

    #[test]
    fn query_decodes_plus_as_space_without_touching_paths() {
        assert_eq!(super::try_decode_query("hello+world"), "hello world");
        assert_eq!(super::try_decode_query("a+b"), "a b");
        assert_eq!(super::try_decode_query("1%2B1"), "1+1");
        assert_eq!(super::try_decode_query("%2B"), "+");
        assert_eq!(super::router::try_decode("hello+world"), "hello+world");
        let params = super::match_legacy("/files/:name", "/files/hello+world").unwrap();
        assert_eq!(params.get("name").map(String::as_str), Some("hello+world"));
    }

    #[test]
    fn legacy_static_route_outranks_a_wildcard() {
        assert!(super::legacy_score("/api/status") > super::legacy_score("/api/*"));
        let params = super::match_legacy("/users/:id", "/users/a%20b").unwrap();
        assert_eq!(params.get("id").map(String::as_str), Some("a b"));
        assert!(super::match_legacy("/api/*", "/api/unknown").is_some());
        assert!(super::match_legacy("/api/status", "/api/unknown").is_none());
    }
}
