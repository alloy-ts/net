//! Client is not a separate type: it is a [`Stack`] whose innermost
//! handler is transport (fetch) instead of a route table. Same
//! Endo/Kleisli arrow, mirrored: middleware wraps transport exactly
//! as middleware wraps routes. Stack routes, server listens, client
//! calls — one composed handler, two hosts.
//!
//! Middleware is supplied up front because registration order is
//! dispatch order: layers registered after the terminal transport
//! handler would never run.

use std::sync::Arc;

use crate::middleware::{HandlerFn, Middleware};
use crate::net::{Context, Next, Request, Stack};

/// Build a client stack: middleware layers over a transport handler.
/// Dispatch requests into it with [`Stack::dispatch`]; relative paths
/// are resolved against `base_url` by the transport wrapper.
pub fn client<E: Send + Sync + 'static>(
    base_url: impl Into<String>,
    middleware: Vec<Middleware<E>>,
    transport: HandlerFn<E>,
) -> Stack<E> {
    let base_url = base_url.into().trim_end_matches('/').to_owned();
    let stack = Stack::new();
    for layer in middleware {
        stack.layer("/*", layer);
    }
    stack.all("/*", move |mut ctx: Context<E>, next: Next<E>| {
        let transport = transport.clone();
        let base_url = base_url.clone();
        async move {
            if ctx.req.url.starts_with('/') {
                ctx.req.url = format!("{base_url}{}", ctx.req.url);
                ctx.req.path = Request::new(&ctx.req.method, &ctx.req.url).path;
            }
            transport.call(ctx, next).await
        }
    });
    stack
}

/// In-process transport: dispatch straight into a stack, no socket.
/// The test/app.request-style transport.
pub fn in_process<E: Send + Sync + 'static>(
    base_url: impl Into<String>,
    middleware: Vec<Middleware<E>>,
    stack: Stack<E>,
) -> Stack<E> {
    let transport: HandlerFn<E> = Arc::new(move |ctx: Context<E>, _next: Next<E>| {
        let stack = stack.clone();
        Box::pin(async move { Ok(stack.dispatch(ctx.req, ctx.env.clone()).await) })
    });
    client(base_url, middleware, transport)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::middleware::{logger, wrap};
    use std::sync::Mutex;

    #[tokio::test]
    async fn client_stack_calls_in_process_stack_through_middleware() {
        let stack = Stack::new();
        stack.get("/ping", |c: Context<()>, _next: Next<()>| async move {
            Ok(c.text("pong", 200))
        });
        stack.get("/me", |c: Context<()>, _next: Next<()>| async move {
            Ok(c.text(
                c.req.header("authorization").unwrap_or("none").to_owned(),
                200,
            ))
        });
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = lines.clone();
        let client = in_process(
            "http://local",
            vec![
                logger(move |line| sink.lock().unwrap().push(line)),
                wrap(|mut ctx: Context<()>, inner: HandlerFn<()>| async move {
                    ctx.req
                        .headers
                        .push(("authorization".into(), "Bearer token-123".into()));
                    inner.call(ctx, Next::empty()).await
                }),
            ],
            stack,
        );
        let env = Arc::new(());
        let res = client
            .dispatch(Request::new("GET", "/ping"), env.clone())
            .await;
        assert_eq!(res.status, 200);
        assert_eq!(res.text(), "pong");
        let res = client.dispatch(Request::new("GET", "/me"), env).await;
        assert_eq!(res.text(), "Bearer token-123");
        assert_eq!(lines.lock().unwrap().len(), 4); // in+out per request
    }
}
