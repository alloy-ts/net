//! Declarative serve overlay: one options value compiles into a
//! [`Stack`], and a server hosts it. Stack routes, server listens —
//! the overlay is only a shorter way to say both.
//!
//! ```ignore
//! let server = ServeOptions::new()
//!     .port(3000)
//!     .route("/ping", |c: Context<Env>, _next: Next<Env>| async move {
//!         Ok(c.text("pong", 200))
//!     })
//!     .fetch(|c: Context<Env>, _next: Next<Env>| async move {
//!         Ok(c.text("not found", 404))
//!     })
//!     .into_server(Env);
//! server.start().await
//! ```
//!
//! No upgrade (websocket) surface yet: that needs a duplex channel in
//! the core, not an options field. Idle-connection timeout is also
//! not wired: it is listener configuration, and the native listener
//! does not expose it yet. Handler timeout is separate and already
//! exists on the stack.

use std::sync::Arc;
use std::time::Duration;

use crate::active_slot::PatchField;
use crate::context::Context;
use crate::middleware::{HandlerFn, Middleware};
use crate::net::{Error, Handler, Next, Response, Stack};

/// One entry in a declarative route table.
pub enum Route<E> {
    /// Handler for every method.
    Handler(HandlerFn<E>),
    /// A static response, rebuilt per request from its buffered
    /// parts. Streamed bodies are one-shot and cannot be replayed.
    Response {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    },
    /// Per-method handlers for one path.
    Methods(Vec<(String, HandlerFn<E>)>),
}

impl<E> Clone for Route<E> {
    fn clone(&self) -> Self {
        match self {
            Route::Handler(handler) => Route::Handler(handler.clone()),
            Route::Response {
                status,
                headers,
                body,
            } => Route::Response {
                status: *status,
                headers: headers.clone(),
                body: body.clone(),
            },
            Route::Methods(methods) => Route::Methods(methods.clone()),
        }
    }
}

/// Imperative registration recorded in the unified config snapshot,
/// so reload preserves it on Keep. A Set/Clear patch on the matching
/// field replaces/clears the whole field, imperative entries included.
pub enum Imperative<E> {
    Route {
        method: String,
        path: String,
        handler: HandlerFn<E>,
    },
    Middleware(Middleware<E>),
    NotFound(HandlerFn<E>),
    Error(Arc<dyn Fn(Error, Context<E>) -> crate::net::Result<Response> + Send + Sync>),
}

impl<E> Clone for Imperative<E> {
    fn clone(&self) -> Self {
        match self {
            Imperative::Route {
                method,
                path,
                handler,
            } => Imperative::Route {
                method: method.clone(),
                path: path.clone(),
                handler: handler.clone(),
            },
            Imperative::Middleware(middleware) => Imperative::Middleware(middleware.clone()),
            Imperative::NotFound(handler) => Imperative::NotFound(handler.clone()),
            Imperative::Error(handler) => Imperative::Error(handler.clone()),
        }
    }
}

/// Reload patch over [`ServeOptions`]: Keep / Clear / Set per field.
#[derive(Default)]
pub struct ServePatch<E> {
    pub host: PatchField<String>,
    pub port: PatchField<u16>,
    pub routes: PatchField<Vec<(String, Route<E>)>>,
    pub middleware: PatchField<Vec<Middleware<E>>>,
    pub fetch: PatchField<HandlerFn<E>>,
    pub error:
        PatchField<Arc<dyn Fn(Error, Context<E>) -> crate::net::Result<Response> + Send + Sync>>,
    pub timeout: PatchField<Duration>,
}

impl<E> Clone for ServePatch<E> {
    fn clone(&self) -> Self {
        Self {
            host: self.host.clone(),
            port: self.port.clone(),
            routes: self.routes.clone(),
            middleware: self.middleware.clone(),
            fetch: self.fetch.clone(),
            error: self.error.clone(),
            timeout: self.timeout.clone(),
        }
    }
}

/// Declarative options that compile into a [`Stack`].
///
/// Registration order is preserved: middleware first (outermost),
/// then routes in the order added, then the `fetch` fallback as the
/// not-found handler, with `error` as the error boundary.
pub struct ServeOptions<E> {
    host: String,
    port: u16,
    routes: Vec<(String, Route<E>)>,
    middleware: Vec<Middleware<E>>,
    fetch: Option<HandlerFn<E>>,
    error: Option<Arc<dyn Fn(Error, Context<E>) -> crate::net::Result<Response> + Send + Sync>>,
    timeout: Option<Duration>,
    imperative: Vec<Imperative<E>>,
}

impl<E> Clone for ServeOptions<E> {
    fn clone(&self) -> Self {
        Self {
            host: self.host.clone(),
            port: self.port.clone(),
            routes: self.routes.clone(),
            middleware: self.middleware.clone(),
            fetch: self.fetch.clone(),
            error: self.error.clone(),
            timeout: self.timeout.clone(),
            imperative: self.imperative.clone(),
        }
    }
}

impl<E> Default for ServeOptions<E> {
    fn default() -> Self {
        Self::new()
    }
}

impl<E> ServeOptions<E> {
    pub fn new() -> Self {
        Self {
            host: "127.0.0.1".to_owned(),
            port: 3000,
            routes: Vec::new(),
            middleware: Vec::new(),
            fetch: None,
            error: None,
            timeout: None,
            imperative: Vec::new(),
        }
    }

    pub fn host(mut self, host: impl Into<String>) -> Self {
        self.host = host.into();
        self
    }

    pub fn port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }

    /// Handler timeout budget for one dispatch (see [`Stack::timeout`]).
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// A middleware layer wrapping every route and the fallback.
    /// First added is outermost.
    pub fn middleware(mut self, middleware: Middleware<E>) -> Self {
        self.middleware.push(middleware);
        self
    }

    /// Route `path` to `handler` for every method.
    pub fn route(mut self, path: impl Into<String>, handler: impl Handler<E> + 'static) -> Self {
        self.routes
            .push((path.into(), Route::Handler(Arc::new(handler))));
        self
    }

    /// Route `path` to a static response for every method.
    /// Panics if the response body is a stream.
    pub fn route_response(mut self, path: impl Into<String>, response: Response) -> Self {
        let body = response
            .body
            .as_bytes()
            .expect("static route response body must be buffered, not a stream")
            .to_vec();
        self.routes.push((
            path.into(),
            Route::Response {
                status: response.status,
                headers: response.headers,
                body,
            },
        ));
        self
    }

    /// Route `path` per method: `("GET", handler)`, `("POST", …)`.
    pub fn route_methods<H>(mut self, path: impl Into<String>, methods: Vec<(&str, H)>) -> Self
    where
        H: Handler<E> + 'static,
    {
        let methods = methods
            .into_iter()
            .map(|(method, handler)| {
                (
                    method.to_ascii_uppercase(),
                    Arc::new(handler) as HandlerFn<E>,
                )
            })
            .collect();
        self.routes.push((path.into(), Route::Methods(methods)));
        self
    }

    /// Fallback handler for requests no route matches.
    pub fn fetch(mut self, handler: impl Handler<E> + 'static) -> Self {
        self.fetch = Some(Arc::new(handler));
        self
    }

    /// Error boundary: a handler error becomes this response.
    pub fn error<F>(mut self, handler: F) -> Self
    where
        F: Fn(Error, Context<E>) -> crate::net::Result<Response> + Send + Sync + 'static,
    {
        self.error = Some(Arc::new(handler));
        self
    }

    /// Record an imperative route registration in the snapshot.
    pub fn register_route(
        &mut self,
        method: &str,
        path: impl Into<String>,
        handler: impl Handler<E> + 'static,
    ) {
        self.imperative.push(Imperative::Route {
            method: method.to_ascii_uppercase(),
            path: path.into(),
            handler: Arc::new(handler),
        });
    }

    pub(crate) fn imperative_route(&mut self, method: String, path: String, handler: HandlerFn<E>) {
        self.imperative.push(Imperative::Route {
            method,
            path,
            handler,
        });
    }

    pub fn register_middleware(&mut self, middleware: Middleware<E>) {
        self.imperative.push(Imperative::Middleware(middleware));
    }

    pub fn register_not_found(&mut self, handler: impl Handler<E> + 'static) {
        self.imperative
            .push(Imperative::NotFound(Arc::new(handler)));
    }

    pub fn register_error<F>(&mut self, handler: F)
    where
        F: Fn(Error, Context<E>) -> crate::net::Result<Response> + Send + Sync + 'static,
    {
        self.imperative.push(Imperative::Error(Arc::new(handler)));
    }

    /// Merge a reload patch against this snapshot. Keep preserves
    /// declarative and imperative entries; Set/Clear replaces/clears
    /// the whole field, imperative entries of that field included.
    pub fn merged(&self, patch: ServePatch<E>) -> Self {
        let mut next = self.clone();
        if let PatchField::Set(host) = &patch.host {
            next.host = host.clone();
        }
        if let PatchField::Set(port) = patch.port {
            if port != 0 {
                next.port = port;
            }
        }
        match patch.routes {
            PatchField::Keep => {}
            PatchField::Clear => {
                next.routes.clear();
                next.imperative
                    .retain(|entry| !matches!(entry, Imperative::Route { .. }));
            }
            PatchField::Set(routes) => {
                next.routes = routes;
                next.imperative
                    .retain(|entry| !matches!(entry, Imperative::Route { .. }));
            }
        }
        match patch.middleware {
            PatchField::Keep => {}
            PatchField::Clear => {
                next.middleware.clear();
                next.imperative
                    .retain(|entry| !matches!(entry, Imperative::Middleware(_)));
            }
            PatchField::Set(middleware) => {
                next.middleware = middleware;
                next.imperative
                    .retain(|entry| !matches!(entry, Imperative::Middleware(_)));
            }
        }
        match patch.fetch {
            PatchField::Keep => {}
            PatchField::Clear => {
                next.fetch = None;
                next.imperative
                    .retain(|entry| !matches!(entry, Imperative::NotFound(_)));
            }
            PatchField::Set(fetch) => {
                next.fetch = Some(fetch);
                next.imperative
                    .retain(|entry| !matches!(entry, Imperative::NotFound(_)));
            }
        }
        match patch.error {
            PatchField::Keep => {}
            PatchField::Clear => {
                next.error = None;
                next.imperative
                    .retain(|entry| !matches!(entry, Imperative::Error(_)));
            }
            PatchField::Set(error) => {
                next.error = Some(error);
                next.imperative
                    .retain(|entry| !matches!(entry, Imperative::Error(_)));
            }
        }
        next.timeout = patch.timeout.resolve_opt(next.timeout);
        next
    }

    /// Compile the options into a stack. Host and port are listener
    /// concerns and are not part of the stack; use
    /// [`ServeOptions::into_server`] natively, or read them back with
    /// [`ServeOptions::host_port`] before compiling.
    pub fn compile(self) -> Stack<E>
    where
        E: Send + Sync + 'static,
    {
        self.try_compile().unwrap_or_else(|error| panic!("{error}"))
    }

    /// Fallible compile: invalid routes return an error, never panic.
    pub fn try_compile(self) -> Result<Stack<E>, String>
    where
        E: Send + Sync + 'static,
    {
        self.try_compile_inner()
    }

    /// Compile from a retained snapshot; result is an immutable
    /// generation snapshot.
    pub fn compile_ref(&self) -> Stack<E>
    where
        E: Send + Sync + 'static,
    {
        self.try_compile_ref()
            .unwrap_or_else(|error| panic!("{error}"))
    }

    /// Fallible compile from a retained snapshot. Compatibility alias
    /// for [`ServeOptions::try_compile`].
    pub fn try_compile_ref(&self) -> Result<Stack<E>, String>
    where
        E: Send + Sync + 'static,
    {
        self.try_compile_inner()
    }

    fn try_compile_inner(&self) -> Result<Stack<E>, String>
    where
        E: Send + Sync + 'static,
    {
        let stack = Stack::new();
        if let Some(timeout) = self.timeout {
            stack.timeout(Some(timeout));
        }
        for layer in &self.middleware {
            stack.layer("/*", layer.clone());
        }
        for entry in &self.imperative {
            if let Imperative::Middleware(layer) = entry {
                stack.layer("/*", layer.clone());
            }
        }
        for (path, route) in &self.routes {
            match route {
                Route::Handler(handler) => {
                    stack
                        .try_add("ALL", path, handler.clone())
                        .map_err(|e| e.to_string())?;
                }
                Route::Response {
                    status,
                    headers,
                    body,
                } => {
                    let (status, headers, body) = (*status, headers.clone(), body.clone());
                    stack.all(path, move |_c: Context<E>, _next: Next<E>| {
                        let mut response = Response::new(status, body.clone());
                        response.headers = headers.clone();
                        async move { Ok(response) }
                    });
                }
                Route::Methods(methods) => {
                    for (method, handler) in methods {
                        stack
                            .try_add(method, path, handler.clone())
                            .map_err(|e| e.to_string())?;
                    }
                }
            }
        }
        for entry in &self.imperative {
            if let Imperative::Route {
                method,
                path,
                handler,
            } = entry
            {
                stack
                    .try_add(method, path, handler.clone())
                    .map_err(|e| e.to_string())?;
            }
        }
        let imperative_not_found = self.imperative.iter().rev().find_map(|entry| match entry {
            Imperative::NotFound(handler) => Some(handler.clone()),
            _ => None,
        });
        if let Some(fetch) = imperative_not_found.or_else(|| self.fetch.clone()) {
            stack.set_not_found(fetch);
        }
        let imperative_error = self.imperative.iter().rev().find_map(|entry| match entry {
            Imperative::Error(handler) => Some(handler.clone()),
            _ => None,
        });
        if let Some(error) = imperative_error.or_else(|| self.error.clone()) {
            stack.on_error(move |err: Error, c: Context<E>| {
                let error = error.clone();
                async move {
                    error(err, c)
                        .unwrap_or_else(|_| Response::new(500, b"Internal Server Error".to_vec()))
                }
            });
        }
        Ok(stack.snapshot())
    }

    /// The configured listener address.
    pub fn host_port(&self) -> (&str, u16) {
        (&self.host, self.port)
    }

    /// Compile and host on the native listener. Not yet listening:
    /// call `start()` (or `start_with_shutdown`) on the server.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn into_server(self, env: E) -> crate::native::Server<E>
    where
        E: Send + Sync + 'static,
    {
        crate::native::Server::from_options(self, env)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::middleware::logger;
    use crate::net::Request;
    use std::sync::Mutex;

    fn text(body: &'static str) -> impl Handler<()> {
        move |c: Context<()>, _next: Next<()>| async move { Ok(c.text(body, 200)) }
    }

    #[tokio::test]
    async fn options_compile_to_a_stack() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = lines.clone();
        let stack = ServeOptions::<()>::new()
            .port(0)
            .middleware(logger(move |line| sink.lock().unwrap().push(line)))
            .route("/ping", text("pong"))
            .route("/users/:id", |c: Context<()>, _next: Next<()>| async move {
                Ok(c.text(c.req.param("id").unwrap_or("?").to_owned(), 200))
            })
            .route_response("/status", Response::new(200, b"OK".to_vec()))
            .route_methods(
                "/posts",
                vec![("GET", text("list")), ("POST", text("created"))],
            )
            .route("/boom", |_c: Context<()>, _next: Next<()>| async move {
                Err(Error::new("boom"))
            })
            .fetch(text("fallback"))
            .error(|_err, c| Ok(c.text("handled", 500)))
            .compile();
        let env = Arc::new(());
        let get = |path: &'static str| {
            let stack = stack.clone();
            let env = env.clone();
            async move { stack.dispatch(Request::new("GET", path), env).await }
        };
        assert_eq!(get("/ping").await.text(), "pong");
        assert_eq!(get("/users/42").await.text(), "42");
        assert_eq!(get("/status").await.text(), "OK");
        assert_eq!(get("/status").await.text(), "OK");
        assert_eq!(get("/posts").await.text(), "list");
        let posted = stack
            .dispatch(Request::new("POST", "/posts"), env.clone())
            .await;
        assert_eq!(posted.text(), "created");
        assert_eq!(get("/nowhere").await.text(), "fallback");
        let boom = get("/boom").await;
        assert_eq!(boom.status, 500);
        assert_eq!(boom.text(), "handled");
        assert!(!lines.lock().unwrap().is_empty());
    }
}
