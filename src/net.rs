//! Platform-free Hono-style server core.
//!
//! This module owns routing, middleware composition, Context and dispatch.
//! It depends on nothing platform-specific: no Axum, Tokio, NAPI or
//! workers-rs. Adapters convert their native request into [`Request`], call
//! [`Server::dispatch`], and convert the [`Response`] back.
//!
//! Handlers are Rust closures. The NAPI adapter wraps JS handlers as
//! [`Handler`] implementations; a Worker adapter supplies its bindings as
//! the environment type `E`.

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::Poll;
use std::time::Duration;

use bytes::Bytes;

pub use crate::body::Body;
use crate::body::BoxByteStream;
use crate::router::{
    Matched, RegExpRouter, Router as RouteMap, SmartRouter, TrieRouter, UnsupportedPath,
};

/// Lock with poison recovery. State behind these mutexes is plain data
/// (route records, pending headers, registries) whose invariants are not
/// held across panic points, so a poisoned guard's contents are still
/// consistent; recovering keeps one panicking handler from taking down
/// every later request, which `.lock().unwrap()` would do.
pub(crate) trait LockRecover<T> {
    fn lock_recover(&self) -> MutexGuard<'_, T>;
}

impl<T> LockRecover<T> for Mutex<T> {
    fn lock_recover(&self) -> MutexGuard<'_, T> {
        self.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Handler future. `Send` on native targets (Axum/Tokio require it);
/// local on wasm32, where JS values are `!Send`.
#[cfg(not(target_arch = "wasm32"))]
pub type HandlerFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
#[cfg(target_arch = "wasm32")]
pub type HandlerFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// Handler error. Converted to a response by the nearest `on_error`
/// handler, or a plain 500 when there is none. A timeout error
/// ([`Error::timeout`]) bypasses `on_error` and becomes a 504: the
/// handler already had its whole budget, so error handling must not
/// extend it.
#[derive(Debug, Clone)]
pub struct Error {
    message: String,
    timeout: bool,
}

impl Error {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            timeout: false,
        }
    }

    /// The handler exceeded the server's configured timeout.
    pub fn timeout() -> Self {
        Self {
            message: "Gateway Timeout".to_owned(),
            timeout: true,
        }
    }

    pub fn is_timeout(&self) -> bool {
        self.timeout
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

impl From<&str> for Error {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<String> for Error {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// An HTTP request.
///
/// The body is either buffered or a stream the adapter supplies. A
/// streamed body is one-shot: reading it consumes it, exactly like a
/// web `Request` whose body has been read.
#[derive(Clone, Debug)]
pub struct Request {
    pub method: String,
    pub url: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Body,
    pub params: HashMap<String, String>,
}

impl Request {
    pub fn new(method: &str, url: &str) -> Self {
        let path = url
            .split(['?', '#'])
            .next()
            .unwrap_or("/")
            .split_once("://")
            .map_or_else(
                || url.split(['?', '#']).next().unwrap_or("/").to_owned(),
                |(_, rest)| match rest.find('/') {
                    Some(index) => rest[index..].to_owned(),
                    None => "/".to_owned(),
                },
            );
        Self {
            method: method.to_ascii_uppercase(),
            url: url.to_owned(),
            path,
            headers: Vec::new(),
            body: Body::empty(),
            params: HashMap::new(),
        }
    }

    pub fn param(&self, name: &str) -> Option<&str> {
        self.params.get(name).map(String::as_str)
    }

    pub fn query(&self, name: &str) -> Option<String> {
        let query = self.url.split_once('?')?.1.split('#').next()?;
        for pair in query.split('&') {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            if decode_query(key) == name {
                return Some(decode_query(value));
            }
        }
        None
    }

    pub fn query_all(&self, name: &str) -> Vec<String> {
        let Some(query) = self
            .url
            .split_once('?')
            .map(|(_, q)| q.split('#').next().unwrap_or(""))
        else {
            return Vec::new();
        };
        query
            .split('&')
            .filter_map(|pair| {
                let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
                (decode_query(key) == name).then(|| decode_query(value))
            })
            .collect()
    }

    pub fn header_all(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
            .collect()
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// The buffered body as text.
    ///
    /// A streamed body has no buffered text: this returns an error and
    /// [`Request::read_text`] drains the stream instead.
    pub fn text(&self) -> Result<String> {
        self.body
            .as_bytes()
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .ok_or_else(|| Error::new("request body is a stream; use `read_text`"))
    }

    /// The buffered body as JSON.
    ///
    /// A streamed body has no buffered JSON: this returns an error and
    /// [`Request::read_json`] drains the stream instead.
    pub fn json(&self) -> Result<serde_json::Value> {
        let bytes = self
            .body
            .as_bytes()
            .ok_or_else(|| Error::new("request body is a stream; use `read_json`"))?;
        serde_json::from_slice(bytes).map_err(|error| Error::new(error.to_string()))
    }

    /// Read the whole body as text, draining a stream if there is one.
    pub async fn read_text(&self) -> Result<String> {
        self.body
            .clone()
            .collect_text()
            .await
            .map_err(|error| Error::new(error.to_string()))
    }

    /// Read the whole body as JSON, draining a stream if there is one.
    pub async fn read_json(&self) -> Result<serde_json::Value> {
        let bytes = self
            .body
            .clone()
            .collect()
            .await
            .map_err(|error| Error::new(error.to_string()))?;
        serde_json::from_slice(&bytes).map_err(|error| Error::new(error.to_string()))
    }

    /// Read the whole body as bytes, draining a stream if there is one.
    pub async fn read_bytes(&self) -> Result<Bytes> {
        self.body
            .clone()
            .collect()
            .await
            .map_err(|error| Error::new(error.to_string()))
    }

    /// Whether the body is produced on demand.
    pub fn is_streamed(&self) -> bool {
        self.body.is_stream()
    }
}

fn decode_query(value: &str) -> String {
    crate::router::try_decode(&value.replace('+', " "))
}

/// An HTTP response.
///
/// The body is either buffered or a stream the handler produced. A
/// streamed body is one-shot: the adapter drains it when it writes the
/// response.
#[derive(Clone, Debug)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Body,
    /// For HEAD responses: length the equivalent GET body would have had.
    pub head_content_length: Option<usize>,
}

impl Response {
    pub fn new(status: u16, body: impl Into<Body>) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: body.into(),
            head_content_length: None,
        }
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        set_header(&mut self.headers, name, value, false);
        self
    }

    /// The buffered body as text.
    ///
    /// A streamed response has no buffered text: this returns the empty
    /// string for it. Use [`Response::is_stream`] to tell the two
    /// apart, or [`Response::read_text`] to drain the stream.
    pub fn text(&self) -> String {
        self.body
            .as_bytes()
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .unwrap_or_default()
    }

    /// Whether the body is produced on demand.
    pub fn is_stream(&self) -> bool {
        self.body.is_stream()
    }

    /// Drain the body and return it as text.
    pub async fn read_text(&self) -> Result<String> {
        self.body
            .clone()
            .collect_text()
            .await
            .map_err(|error| Error::new(error.to_string()))
    }

    /// 504 for a handler that exceeded the configured timeout.
    pub fn gateway_timeout() -> Self {
        Self::new(504, b"Gateway Timeout".to_vec())
            .header("content-type", "text/plain; charset=UTF-8")
    }
}

/// RFC 9110 token characters for header names; values must not contain
/// CR/LF or other controls (response-splitting defense in depth —
/// adapters also validate at their boundaries). Invalid headers are
/// dropped rather than emitted.
pub(crate) fn valid_header(name: &str, value: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
        && value
            .bytes()
            .all(|b| b == b'\t' || (0x20..=0x7e).contains(&b) || b >= 0x80)
}

fn set_header(headers: &mut Vec<(String, String)>, name: &str, value: &str, append: bool) {
    if !valid_header(name, value) {
        return;
    }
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

#[derive(Default)]
struct Pending {
    status: Option<u16>,
    headers: Vec<(String, String)>,
}

/// Per-request context: the Hono `c` object.
pub struct Context<E> {
    pub req: Request,
    pub env: Arc<E>,
    vars: Arc<Mutex<HashMap<TypeId, Box<dyn Any + Send + Sync>>>>,
    pending: Arc<Mutex<Pending>>,
}

impl<E> Clone for Context<E> {
    /// Cheap enough for middleware: request body is copied, variables,
    /// env and pending response state are shared. Clone before
    /// `next.run(c)` to set headers after the chain returns.
    fn clone(&self) -> Self {
        self.snapshot()
    }
}

impl<E> Context<E> {
    fn new(req: Request, env: Arc<E>, pending: Arc<Mutex<Pending>>) -> Self {
        Self {
            req,
            env,
            vars: Arc::new(Mutex::new(HashMap::new())),
            pending,
        }
    }

    /// Snapshot for error handlers; variables and pending headers are shared.
    fn snapshot(&self) -> Self {
        Self {
            req: self.req.clone(),
            env: self.env.clone(),
            vars: self.vars.clone(),
            pending: self.pending.clone(),
        }
    }

    /// Typed per-request variables, the Rust form of `c.set` / `c.get`.
    pub fn set<T: Send + Sync + 'static>(&self, value: T) {
        self.vars
            .lock_recover()
            .insert(TypeId::of::<T>(), Box::new(value));
    }

    pub fn get<T: Clone + Send + Sync + 'static>(&self) -> Option<T> {
        self.vars
            .lock_recover()
            .get(&TypeId::of::<T>())
            .and_then(|value| value.downcast_ref::<T>())
            .cloned()
    }

    /// Status applied to the final response unless a handler sets its own.
    pub fn status(&self, status: u16) {
        self.pending.lock_recover().status = Some(status);
    }

    /// Header applied to the final response, including after `next()`.
    pub fn header(&self, name: &str, value: &str) {
        set_header(&mut self.pending.lock_recover().headers, name, value, false);
    }

    pub fn text(&self, body: impl Into<String>, status: u16) -> Response {
        Response::new(status, body.into().into_bytes())
            .header("content-type", "text/plain; charset=UTF-8")
    }

    pub fn json(&self, value: &serde_json::Value, status: u16) -> Response {
        Response::new(status, value.to_string().into_bytes())
            .header("content-type", "application/json")
    }

    pub fn html(&self, body: impl Into<String>, status: u16) -> Response {
        Response::new(status, body.into().into_bytes())
            .header("content-type", "text/html; charset=UTF-8")
    }

    pub fn redirect(&self, location: &str, status: u16) -> Response {
        Response::new(status, Vec::new()).header("location", location)
    }

    pub fn not_found(&self) -> Response {
        self.text("404 Not Found", 404)
    }

    /// A response whose body is produced by a stream.
    ///
    /// The stream is written as it produces chunks: the body is never
    /// held in memory as a whole.
    pub fn stream(&self, stream: BoxByteStream, content_type: &str) -> Response {
        Response::new(200, Body::stream(stream)).header("content-type", content_type)
    }

    /// A Server-Sent Events response.
    ///
    /// The events are framed by [`crate::sse`]; the body is streamed to
    /// the client as they are produced.
    pub fn sse(&self, stream: crate::sse::SseStream) -> Response {
        self.stream(stream.boxed(), "text/event-stream")
            .header("cache-control", "no-cache")
    }
}

/// The rest of the middleware chain.
pub struct Next<E> {
    chain: Arc<Chain<E>>,
    index: usize,
}

impl<E> Next<E> {
    /// An exhausted chain: running it yields the not-found response.
    /// Middleware (`crate::middleware`) uses this when it invokes the
    /// handler it wraps directly instead of through the chain.
    pub(crate) fn empty() -> Self {
        Self {
            chain: Arc::new(Chain {
                slots: Vec::new(),
                not_found: None,
                on_error: None,
            }),
            index: 0,
        }
    }

    pub fn run(self, ctx: Context<E>) -> HandlerFuture<'static, Response>
    where
        E: Send + Sync + 'static,
    {
        Box::pin(run_chain(self.chain, self.index, ctx))
    }
}

/// One route or middleware handler.
pub trait Handler<E>: Send + Sync {
    fn call(&self, ctx: Context<E>, next: Next<E>) -> HandlerFuture<'_, Result<Response>>;
}

// Handler futures are `Send` natively (Axum/Tokio) and local on
// wasm32, where awaiting `next.run(c)` yields a `!Send` future.
#[cfg(not(target_arch = "wasm32"))]
impl<E, F, Fut> Handler<E> for F
where
    F: Fn(Context<E>, Next<E>) -> Fut + Send + Sync,
    Fut: Future<Output = Result<Response>> + Send + 'static,
{
    fn call(&self, ctx: Context<E>, next: Next<E>) -> HandlerFuture<'_, Result<Response>> {
        Box::pin((self)(ctx, next))
    }
}

#[cfg(target_arch = "wasm32")]
impl<E, F, Fut> Handler<E> for F
where
    F: Fn(Context<E>, Next<E>) -> Fut + Send + Sync,
    Fut: Future<Output = Result<Response>> + 'static,
{
    fn call(&self, ctx: Context<E>, next: Next<E>) -> HandlerFuture<'_, Result<Response>> {
        Box::pin((self)(ctx, next))
    }
}

/// An `on_error` handler.
pub trait ErrorHandler<E>: Send + Sync {
    fn call(&self, error: Error, ctx: Context<E>) -> HandlerFuture<'_, Response>;
}

#[cfg(not(target_arch = "wasm32"))]
impl<E, F, Fut> ErrorHandler<E> for F
where
    F: Fn(Error, Context<E>) -> Fut + Send + Sync,
    Fut: Future<Output = Response> + Send + 'static,
{
    fn call(&self, error: Error, ctx: Context<E>) -> HandlerFuture<'_, Response> {
        Box::pin((self)(error, ctx))
    }
}

#[cfg(target_arch = "wasm32")]
impl<E, F, Fut> ErrorHandler<E> for F
where
    F: Fn(Error, Context<E>) -> Fut + Send + Sync,
    Fut: Future<Output = Response> + 'static,
{
    fn call(&self, error: Error, ctx: Context<E>) -> HandlerFuture<'_, Response> {
        Box::pin((self)(error, ctx))
    }
}

struct Slot<E> {
    handler: Arc<dyn Handler<E>>,
    params: HashMap<String, String>,
    on_error: Option<Arc<dyn ErrorHandler<E>>>,
}

struct Chain<E> {
    slots: Vec<Slot<E>>,
    not_found: Option<Arc<dyn Handler<E>>>,
    on_error: Option<Arc<dyn ErrorHandler<E>>>,
}

async fn run_chain<E: Send + Sync + 'static>(
    chain: Arc<Chain<E>>,
    index: usize,
    mut ctx: Context<E>,
) -> Response {
    let Some(slot) = chain.slots.get(index) else {
        return match &chain.not_found {
            Some(handler) => {
                let next = Next {
                    chain: chain.clone(),
                    index: chain.slots.len(),
                };
                let fallback = ctx.snapshot();
                match handler.call(ctx, next).await {
                    Ok(response) => response,
                    Err(error) if error.is_timeout() => Response::gateway_timeout(),
                    Err(error) => run_error(&chain, None, error, fallback).await,
                }
            }
            None => ctx.not_found(),
        };
    };
    ctx.req.params = slot.params.clone();
    let handler = slot.handler.clone();
    let on_error = slot.on_error.clone();
    let next = Next {
        chain: chain.clone(),
        index: index + 1,
    };
    let fallback = ctx.snapshot();
    match handler.call(ctx, next).await {
        Ok(response) => response,
        Err(error) if error.is_timeout() => Response::gateway_timeout(),
        Err(error) => run_error(&chain, on_error, error, fallback).await,
    }
}

async fn run_error<E: Send + Sync + 'static>(
    chain: &Chain<E>,
    slot_error: Option<Arc<dyn ErrorHandler<E>>>,
    error: Error,
    ctx: Context<E>,
) -> Response {
    if error.is_timeout() {
        return Response::gateway_timeout();
    }
    let handler = slot_error.or_else(|| chain.on_error.clone());
    match handler {
        Some(handler) => handler.call(error, ctx).await,
        None => Response::new(500, b"Internal Server Error".to_vec())
            .header("content-type", "text/plain; charset=UTF-8"),
    }
}

struct Record<E> {
    method: String,
    path: String,
    base_path: String,
    handler: Arc<dyn Handler<E>>,
    on_error: Option<Arc<dyn ErrorHandler<E>>>,
}

impl<E> Clone for Record<E> {
    fn clone(&self) -> Self {
        Self {
            method: self.method.clone(),
            path: self.path.clone(),
            base_path: self.base_path.clone(),
            handler: self.handler.clone(),
            on_error: self.on_error.clone(),
        }
    }
}

/// Which registration-order router a [`Server`] matches with.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RouterKind {
    #[default]
    Smart,
    RegExp,
    Trie,
}

enum AnyRouter {
    Smart(SmartRouter<u32>),
    RegExp(RegExpRouter<u32>),
    Trie(TrieRouter<u32>),
}

impl AnyRouter {
    fn new(kind: RouterKind) -> Self {
        match kind {
            RouterKind::Smart => Self::Smart(SmartRouter::default()),
            RouterKind::RegExp => Self::RegExp(RegExpRouter::default()),
            RouterKind::Trie => Self::Trie(TrieRouter::default()),
        }
    }

    fn add(
        &mut self,
        method: &str,
        path: &str,
        handler: u32,
    ) -> std::result::Result<(), UnsupportedPath> {
        match self {
            Self::Smart(router) => router.add(method, path, handler),
            Self::RegExp(router) => router.add(method, path, handler),
            Self::Trie(router) => router.add(method, path, handler),
        }
    }

    fn match_route(&self, method: &str, path: &str) -> Vec<Matched<u32>> {
        match self {
            Self::Smart(router) => router.match_route(method, path),
            Self::RegExp(router) => router.match_route(method, path),
            Self::Trie(router) => router.match_route(method, path),
        }
    }
}

struct Inner<E> {
    router: Mutex<AnyRouter>,
    records: Mutex<Vec<Record<E>>>,
    not_found: Mutex<Option<Arc<dyn Handler<E>>>>,
    on_error: Mutex<Option<Arc<dyn ErrorHandler<E>>>>,
    strict: std::sync::atomic::AtomicBool,
    timeout: Mutex<Option<Duration>>,
}

/// A Hono-style application. Registration order is dispatch order.
///
/// Cloning is cheap and shares the route table: a clone is a registration
/// view (see [`Server::base_path`]), matching the JS `Server` semantics.
/// Registration takes `&self` and may happen while dispatching; dispatch
/// snapshots the matched chain before running it.
pub struct Server<E = ()> {
    inner: Arc<Inner<E>>,
    base_path: String,
}

impl<E> Clone for Server<E> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            base_path: self.base_path.clone(),
        }
    }
}

impl<E> Default for Server<E> {
    fn default() -> Self {
        Self::new()
    }
}

impl<E> Server<E> {
    pub fn new() -> Self {
        Self::with_router(RouterKind::Smart)
    }

    pub fn with_router(kind: RouterKind) -> Self {
        Self {
            inner: Arc::new(Inner {
                router: Mutex::new(AnyRouter::new(kind)),
                records: Mutex::new(Vec::new()),
                not_found: Mutex::new(None),
                on_error: Mutex::new(None),
                strict: std::sync::atomic::AtomicBool::new(true),
                timeout: Mutex::new(None),
            }),
            base_path: "/".to_owned(),
        }
    }

    /// `false`: `/hello/` matches `/hello`.
    pub fn strict(&self, strict: bool) -> Self {
        self.inner
            .strict
            .store(strict, std::sync::atomic::Ordering::SeqCst);
        self.clone()
    }

    pub fn is_strict(&self) -> bool {
        self.inner.strict.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Handler timeout budget for one dispatch, shared by registration
    /// views. `None` (the default) disables it: like Hono, there is no
    /// built-in limit, so long handlers keep working until a server
    /// opts in. The core owns no timer; adapters enforce the budget
    /// (see [`Server::dispatch_with_timer`]).
    pub fn timeout(&self, timeout: Option<Duration>) -> Self {
        *self.inner.timeout.lock_recover() = timeout;
        self.clone()
    }

    pub fn timeout_duration(&self) -> Option<Duration> {
        *self.inner.timeout.lock_recover()
    }

    /// Register a handler, reporting unsupported patterns instead of
    /// panicking. Adapters (NAPI) use this; Rust callers use the verb
    /// methods below.
    pub fn try_add(
        &self,
        method: &str,
        path: &str,
        handler: Arc<dyn Handler<E>>,
    ) -> std::result::Result<(), UnsupportedPath> {
        self.try_add_with_error(method, path, handler, None)
    }

    pub(crate) fn try_add_with_error(
        &self,
        method: &str,
        path: &str,
        handler: Arc<dyn Handler<E>>,
        on_error: Option<Arc<dyn ErrorHandler<E>>>,
    ) -> std::result::Result<(), UnsupportedPath> {
        let full = merge_path(&self.base_path, path);
        let mut records = self.inner.records.lock_recover();
        let id = records.len() as u32;
        self.inner.router.lock_recover().add(method, &full, id)?;
        records.push(Record {
            method: method.to_ascii_uppercase(),
            path: full,
            base_path: self.base_path.clone(),
            handler,
            on_error,
        });
        Ok(())
    }

    fn add(&self, method: &str, path: &str, handler: Arc<dyn Handler<E>>) -> Self {
        // Registration of an unsupported pattern is a programming error,
        // surfaced immediately rather than at dispatch time.
        self.try_add(method, path, handler)
            .unwrap_or_else(|error| panic!("{error}"));
        self.clone()
    }

    pub fn use_(&self, path: &str, handler: impl Handler<E> + 'static) -> Self {
        self.add("ALL", path, Arc::new(handler))
    }

    pub fn all(&self, path: &str, handler: impl Handler<E> + 'static) -> Self {
        self.add("ALL", path, Arc::new(handler))
    }

    pub fn on(&self, methods: &[&str], path: &str, handler: impl Handler<E> + 'static) -> Self {
        let handler: Arc<dyn Handler<E>> = Arc::new(handler);
        for method in methods {
            self.add(method, path, handler.clone());
        }
        self.clone()
    }

    pub fn get(&self, path: &str, handler: impl Handler<E> + 'static) -> Self {
        self.add("GET", path, Arc::new(handler))
    }

    pub fn post(&self, path: &str, handler: impl Handler<E> + 'static) -> Self {
        self.add("POST", path, Arc::new(handler))
    }

    pub fn put(&self, path: &str, handler: impl Handler<E> + 'static) -> Self {
        self.add("PUT", path, Arc::new(handler))
    }

    pub fn patch(&self, path: &str, handler: impl Handler<E> + 'static) -> Self {
        self.add("PATCH", path, Arc::new(handler))
    }

    pub fn delete(&self, path: &str, handler: impl Handler<E> + 'static) -> Self {
        self.add("DELETE", path, Arc::new(handler))
    }

    /// Mount a sub-application under `prefix`, copying its routes as they
    /// are now (later registrations on the sub-app do not appear). The
    /// sub-app's `on_error` becomes the error boundary for its routes;
    /// its `not_found` is not carried over.
    pub fn route(&self, prefix: &str, sub: &Server<E>) -> Self {
        self.try_route(prefix, sub)
            .unwrap_or_else(|error| panic!("{error}"));
        self.clone()
    }

    pub fn try_route(
        &self,
        prefix: &str,
        sub: &Server<E>,
    ) -> std::result::Result<(), UnsupportedPath> {
        let target = self.base_path(prefix);
        let sub_error = sub.inner.on_error.lock_recover().clone();
        let records = sub.inner.records.lock_recover().clone();
        for record in records {
            if !belongs_to(&record.base_path, &sub.base_path) {
                continue;
            }
            // record.path is absolute within the sub-app (including any
            // basePath view prefix); the mount prefix is prepended.
            let relative = &record.path;
            target.try_add_with_error(
                &record.method,
                relative,
                record.handler,
                record.on_error.or_else(|| sub_error.clone()),
            )?;
        }
        Ok(())
    }

    /// A registration view that prefixes every path. Shares the route
    /// table with this server.
    pub fn base_path(&self, prefix: &str) -> Self {
        Self {
            inner: self.inner.clone(),
            base_path: merge_path(&self.base_path, prefix),
        }
    }

    pub fn not_found(&self, handler: impl Handler<E> + 'static) -> Self {
        *self.inner.not_found.lock_recover() = Some(Arc::new(handler));
        self.clone()
    }

    pub fn on_error(&self, handler: impl ErrorHandler<E> + 'static) -> Self {
        *self.inner.on_error.lock_recover() = Some(Arc::new(handler));
        self.clone()
    }

    pub(crate) fn base_path_str(&self) -> &str {
        &self.base_path
    }

    pub(crate) fn set_not_found(&self, handler: Arc<dyn Handler<E>>) {
        *self.inner.not_found.lock_recover() = Some(handler);
    }

    pub(crate) fn set_on_error(&self, handler: Arc<dyn ErrorHandler<E>>) {
        *self.inner.on_error.lock_recover() = Some(handler);
    }

    /// Whether any route or middleware matches, before `not_found`.
    /// Adapters use this to gate fallback handlers.
    pub fn has_match(&self, method: &str, path: &str) -> bool {
        let path = self.adjust_path(path);
        let method = self.effective_method(method, &path);
        !self
            .inner
            .router
            .lock_recover()
            .match_route(&method, &path)
            .is_empty()
    }

    fn adjust_path(&self, path: &str) -> String {
        let mut path = path.to_owned();
        if !self.is_strict() && path.len() > 1 && path.ends_with('/') {
            path.pop();
        }
        path
    }

    fn effective_method(&self, method: &str, path: &str) -> String {
        if method.eq_ignore_ascii_case("HEAD")
            && !self
                .inner
                .router
                .lock_recover()
                .match_route("HEAD", path)
                .iter()
                .any(|route| route.method == "HEAD")
        {
            "GET".to_owned()
        } else {
            method.to_ascii_uppercase()
        }
    }

    /// Alias for [`Server::dispatch`], the WinterCG fetch shape.
    pub async fn fetch(&self, req: Request, env: Arc<E>) -> Response
    where
        E: Send + Sync + 'static,
    {
        self.dispatch(req, env).await
    }

    /// Dispatch, racing the handler chain against an adapter-supplied
    /// timer. If the timer fires first the dispatch future is dropped
    /// (cancelling the handler) and a 504 is returned; a response that
    /// is ready in the same poll wins. The timer is a plain future so
    /// the core stays platform-free: Tokio `sleep` natively, a JS
    /// `setTimeout` promise on wasm32.
    pub async fn dispatch_with_timer(
        &self,
        req: Request,
        env: Arc<E>,
        timer: impl Future<Output = ()>,
    ) -> Response
    where
        E: Send + Sync + 'static,
    {
        let head = req.method.eq_ignore_ascii_case("HEAD");
        let mut dispatch = Box::pin(self.dispatch(req, env));
        let mut timer = Box::pin(timer);
        let mut response = std::future::poll_fn(|cx| {
            if let Poll::Ready(response) = dispatch.as_mut().poll(cx) {
                return Poll::Ready(response);
            }
            if timer.as_mut().poll(cx).is_ready() {
                return Poll::Ready(Response::gateway_timeout());
            }
            Poll::Pending
        })
        .await;
        if head && response.status == 504 {
            response.head_content_length = response.body.len();
            response.body = Body::empty();
        }
        response
    }

    /// Dispatch one request. This is the fetch handler every adapter calls.
    pub async fn dispatch(&self, mut req: Request, env: Arc<E>) -> Response
    where
        E: Send + Sync + 'static,
    {
        req.path = self.adjust_path(&req.path);
        let head = req.method.eq_ignore_ascii_case("HEAD");
        let method = self.effective_method(&req.method, &req.path);
        let matched = self
            .inner
            .router
            .lock_recover()
            .match_route(&method, &req.path);
        let slots = {
            let records = self.inner.records.lock_recover();
            matched
                .into_iter()
                .filter_map(|matched| {
                    records.get(matched.handler as usize).map(|record| Slot {
                        handler: record.handler.clone(),
                        params: matched.params,
                        on_error: record.on_error.clone(),
                    })
                })
                .collect::<Vec<_>>()
        };
        let chain = Arc::new(Chain {
            slots,
            not_found: self.inner.not_found.lock_recover().clone(),
            on_error: self.inner.on_error.lock_recover().clone(),
        });
        let pending = Arc::new(Mutex::new(Pending::default()));
        let ctx = Context::new(req, env, pending.clone());
        let mut response = run_chain(chain, 0, ctx).await;
        let pending = pending.lock_recover();
        if let Some(status) = pending.status
            && response.status == 200
        {
            response.status = status;
        }
        for (name, value) in &pending.headers {
            set_header(&mut response.headers, name, value, false);
        }
        if head {
            // A streamed body has no known length; a handler that knows
            // it (serve_static) sets `head_content_length` itself.
            response.head_content_length = response.body.len().or(response.head_content_length);
            response.body = Body::empty();
        }
        response
    }
}

fn belongs_to(record_base: &str, app_base: &str) -> bool {
    app_base == "/" || record_base == app_base || record_base.starts_with(&format!("{app_base}/"))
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

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use serde_json::json;

    #[derive(Default)]
    struct Env {
        token: String,
    }

    fn app() -> Server<Env> {
        let app = Server::new();
        app.use_("/*", |c: Context<Env>, next: Next<Env>| async move {
            let after = c.clone();
            let response = next.run(c).await;
            after.header("x-after", "1");
            Ok(response)
        });
        app.use_("/admin/*", |c: Context<Env>, next: Next<Env>| async move {
            if c.env.token != "secret" {
                return Ok(c.text("unauthorized", 401));
            }
            c.set("ada".to_owned());
            Ok(next.run(c).await)
        });
        app.get(
            "/admin/me",
            |c: Context<Env>, _next: Next<Env>| async move {
                Ok(c.text(c.get::<String>().unwrap_or_default(), 200))
            },
        );
        app.get(
            "/posts/:id",
            |c: Context<Env>, _next: Next<Env>| async move {
                Ok(c.text(
                    format!(
                        "{} page {}",
                        c.req.param("id").unwrap_or(""),
                        c.req.query("page").unwrap_or_else(|| "1".into())
                    ),
                    200,
                ))
            },
        );
        app.post("/posts", |c: Context<Env>, _next: Next<Env>| async move {
            let body = c.req.json()?;
            Ok(c.json(&json!({ "created": body["title"] }), 201))
        });
        let books = Server::new();
        books.get("/:id", |c: Context<Env>, _next: Next<Env>| async move {
            Ok(c.text(format!("book {}", c.req.param("id").unwrap_or("")), 200))
        });
        app.route("/books", &books);
        app.base_path("/v2")
            .get("/ping", |c: Context<Env>, _next: Next<Env>| async move {
                Ok(c.text("pong v2", 200))
            });
        app.get("/boom", |_c: Context<Env>, _next: Next<Env>| async move {
            Err(Error::from("boom"))
        });
        app.not_found(
            |c: Context<Env>, _next: Next<Env>| async move { Ok(c.text("missing", 404)) },
        );
        app.on_error(|error: Error, c: Context<Env>| async move { c.text(error.to_string(), 500) });
        app
    }

    fn env() -> Arc<Env> {
        Arc::new(Env {
            token: "secret".into(),
        })
    }

    #[test]
    fn lock_recover_survives_poisoning() {
        let mutex = Mutex::new(vec![1]);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = mutex.lock_recover();
            panic!("poison");
        }));
        assert!(mutex.is_poisoned());
        mutex.lock_recover().push(2);
        assert_eq!(*mutex.lock_recover(), [1, 2]);
    }

    #[test]
    fn invalid_headers_are_dropped() {
        let response = Response::new(200, Vec::new())
            .header("x-ok", "fine")
            .header("x-bad", "a\r\nInjected: 1")
            .header("bad name", "v")
            .header("", "v");
        assert_eq!(response.headers, [("x-ok".into(), "fine".into())]);
    }

    #[tokio::test]
    async fn hono_surface_dispatches() {
        let app = app();
        let res = app
            .dispatch(Request::new("GET", "http://x/posts/42?page=2"), env())
            .await;
        assert_eq!(res.status, 200);
        assert_eq!(res.text(), "42 page 2");
        assert_eq!(
            res.headers
                .iter()
                .find(|(k, _)| k == "x-after")
                .map(|(_, v)| v.as_str()),
            Some("1")
        );

        let res = app
            .dispatch(Request::new("GET", "http://x/admin/me"), env())
            .await;
        assert_eq!(res.text(), "ada");

        let res = app
            .dispatch(
                Request::new("GET", "http://x/admin/me"),
                Arc::new(Env::default()),
            )
            .await;
        assert_eq!(res.status, 401);

        let mut req = Request::new("POST", "http://x/posts");
        req.body = br#"{"title":"hi"}"#.to_vec().into();
        let res = app.dispatch(req, env()).await;
        assert_eq!(res.status, 201);
        assert_eq!(res.text(), r#"{"created":"hi"}"#);

        let res = app
            .dispatch(Request::new("GET", "http://x/books/7"), env())
            .await;
        assert_eq!(res.text(), "book 7");

        let res = app
            .dispatch(Request::new("GET", "http://x/v2/ping"), env())
            .await;
        assert_eq!(res.text(), "pong v2");

        let res = app
            .dispatch(Request::new("GET", "http://x/nope"), env())
            .await;
        assert_eq!(res.status, 404);
        assert_eq!(res.text(), "missing");

        let res = app
            .dispatch(Request::new("GET", "http://x/boom"), env())
            .await;
        assert_eq!(res.status, 500);
        assert_eq!(res.text(), "boom");

        let res = app
            .dispatch(Request::new("HEAD", "http://x/posts/42"), env())
            .await;
        assert_eq!(res.status, 200);
        assert!(res.body.is_empty());
    }

    #[tokio::test]
    async fn a_handler_can_return_a_streamed_body() {
        let app = Server::<Env>::new();
        app.get("/stream", |c: Context<Env>, _next: Next<Env>| async move {
            let chunks = futures_util::stream::iter(vec![
                Ok::<bytes::Bytes, String>("one".into()),
                Ok("two".into()),
            ]);
            Ok(c.stream(
                Box::pin(chunks.map(|chunk| chunk.map_err(crate::body::StreamError::new))),
                "text/plain",
            ))
        });
        let res = app
            .dispatch(Request::new("GET", "http://x/stream"), env())
            .await;
        assert_eq!(res.status, 200);
        assert!(res.is_stream());
        assert_eq!(res.text(), "");
        assert_eq!(res.read_text().await.unwrap(), "onetwo");
    }

    #[tokio::test]
    async fn a_streamed_request_body_is_read_through_read_text() {
        let app = Server::<Env>::new();
        app.post("/echo", |c: Context<Env>, _next: Next<Env>| async move {
            let body = c.req.read_text().await?;
            Ok(c.text(body, 200))
        });
        let mut request = Request::new("POST", "http://x/echo");
        let chunks = futures_util::stream::iter(vec![
            Ok::<bytes::Bytes, String>("he".into()),
            Ok("llo".into()),
        ]);
        request.body = crate::body::Body::stream(Box::pin(
            chunks.map(|chunk| chunk.map_err(crate::body::StreamError::new)),
        ));
        let res = app.dispatch(request, env()).await;
        assert_eq!(res.status, 200);
        assert_eq!(res.text(), "hello");
    }

    #[tokio::test]
    async fn a_streamed_request_body_has_no_buffered_text() {
        let request = Request::new("POST", "http://x/echo");
        assert!(!request.is_streamed());
        assert_eq!(request.text().unwrap(), "");
        let mut streamed = Request::new("POST", "http://x/echo");
        streamed.body = crate::body::Body::stream(Box::pin(futures_util::stream::empty()));
        assert!(streamed.is_streamed());
        let error = streamed.text().unwrap_err();
        assert!(error.to_string().contains("stream"));
    }

    #[tokio::test]
    async fn handler_timeout_returns_504_and_fast_handlers_are_unaffected() {
        let app = Server::<Env>::new();
        assert_eq!(app.timeout_duration(), None);
        app.timeout(Some(Duration::from_millis(20)));
        assert_eq!(app.timeout_duration(), Some(Duration::from_millis(20)));
        app.get("/hang", |_c: Context<Env>, _next: Next<Env>| async move {
            std::future::pending::<Result<Response>>().await
        });
        app.get("/fast", |c: Context<Env>, _next: Next<Env>| async move {
            Ok(c.text("ok", 200))
        });
        // on_error must not extend a timed-out handler's budget.
        app.on_error(|_error: Error, c: Context<Env>| async move { c.text("handled", 500) });

        let started = std::time::Instant::now();
        let res = app
            .dispatch_with_timer(
                Request::new("GET", "http://x/hang"),
                env(),
                tokio::time::sleep(Duration::from_millis(20)),
            )
            .await;
        assert_eq!(res.status, 504);
        assert_eq!(res.text(), "Gateway Timeout");
        assert!(started.elapsed() < Duration::from_secs(2));

        let res = app
            .dispatch_with_timer(
                Request::new("GET", "http://x/fast"),
                env(),
                tokio::time::sleep(Duration::from_millis(20)),
            )
            .await;
        assert_eq!(res.status, 200);
        assert_eq!(res.text(), "ok");

        // A timeout error raised by a handler bypasses on_error.
        let app = Server::<Env>::new();
        app.get("/slow", |_c: Context<Env>, _next: Next<Env>| async move {
            Err(Error::timeout())
        });
        app.on_error(|_error: Error, c: Context<Env>| async move { c.text("handled", 500) });
        let res = app
            .dispatch(Request::new("GET", "http://x/slow"), env())
            .await;
        assert_eq!(res.status, 504);
    }
}
