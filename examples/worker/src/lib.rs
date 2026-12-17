//! Example Worker: examples/net_server.rs routes on the wasm32 adapter.
//!
//! Build/deploy shape is worker-build (see wrangler.toml); locally:
//! `cargo check --target wasm32-unknown-unknown` in this directory.

use alloy_net::net::{Context, Error, Next, Server};
use serde_json::json;
use worker::{Context as WorkerContext, Env, Request, Response, Result, event};

fn app() -> Server<Env> {
    let app = Server::new();
    app.use_("/*", |c: Context<Env>, next: Next<Env>| async move {
        Ok(next.run(c).await.header("x-after", "1"))
    });
    app.use_("/admin/*", |c: Context<Env>, next: Next<Env>| async move {
        let token = c
            .env
            .var("TOKEN")
            .map(|v| v.to_string())
            .unwrap_or_default();
        if token != "secret" {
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
    app.get("/ping", |c: Context<Env>, _next: Next<Env>| async move {
        Ok(c.text("pong", 200))
    });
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
    app.not_found(|c: Context<Env>, _next: Next<Env>| async move { Ok(c.text("missing", 404)) });
    app.on_error(|error: Error, c: Context<Env>| async move { c.text(error.to_string(), 500) });
    app
}

#[event(fetch)]
async fn fetch(req: Request, env: Env, _ctx: WorkerContext) -> Result<Response> {
    alloy_net::worker::dispatch(&app(), req, env).await
}
