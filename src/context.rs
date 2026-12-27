//! Context: the envelope type. One per request — request, env,
//! typed vars, pending status/headers, response state. Handlers and
//! middleware receive it; adapters construct it via dispatch.

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::body::{Body, BoxByteStream};
use crate::net::{LockRecover, Request, Response, set_header};

#[derive(Default)]
pub(crate) struct Pending {
    pub(crate) status: Option<u16>,
    pub(crate) headers: Vec<(String, String)>,
}

/// Per-request context: the Hono `c` object.
pub struct Context<E> {
    pub req: Request,
    pub env: Arc<E>,
    vars: Arc<Mutex<HashMap<TypeId, Box<dyn Any + Send + Sync>>>>,
    pending: Arc<Mutex<Pending>>,
    /// Framework-owned cancellation: deadline expiry or disconnect.
    /// Never the caller's request signal, which is read-only.
    cancelled: Arc<AtomicBool>,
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
    pub(crate) fn new(req: Request, env: Arc<E>, pending: Arc<Mutex<Pending>>) -> Self {
        Self {
            req,
            env,
            vars: Arc::new(Mutex::new(HashMap::new())),
            pending,
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Snapshot for error handlers; variables and pending headers are shared.
    pub(crate) fn snapshot(&self) -> Self {
        Self {
            req: self.req.clone(),
            env: self.env.clone(),
            vars: self.vars.clone(),
            pending: self.pending.clone(),
            cancelled: self.cancelled.clone(),
        }
    }

    /// Whether framework cancellation fired (deadline/disconnect).
    /// Cooperative: handlers poll this or race their work against it;
    /// uncooperative work is not forcibly terminated.
    pub fn signal_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub(crate) fn cancel_signal(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    pub(crate) fn signal_token(&self) -> Arc<AtomicBool> {
        self.cancelled.clone()
    }

    pub(crate) fn set_signal_token(&mut self, token: Arc<AtomicBool>) {
        self.cancelled = token;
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

