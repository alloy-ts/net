//! Hono-style API in pure Rust, served by the Axum adapter.
//!
//! Run: `cargo run --example net_server` (PORT env, default 3000).

use alloy_net::middleware::{CorsOptions, SecureHeadersOptions, cors, logger, secure_headers};
use alloy_net::net::{Context, Error, Next};
use alloy_net::Server;
use serde_json::json;

#[derive(Default)]
struct Env {
    token: String,
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let app = Server::new();
    // Built-in middleware are Endo values: compose a stack, register
    // it as one layer. First in the listing is outermost.
    let stack = logger(|line| eprintln!("{line}"))
        .then(cors(CorsOptions::default()))
        .then(secure_headers(SecureHeadersOptions::default()));
    app.layer("/*", stack);
    app.use_("/*", |c: Context<Env>, next: Next<Env>| async move {
        Ok(next.run(c).await.header("x-after", "1"))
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

    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(3000);
    let env = Env {
        token: std::env::var("TOKEN").unwrap_or_else(|_| "secret".into()),
    };
    println!("listening on http://127.0.0.1:{port}");
    alloy_net::native::serve(app, env, "127.0.0.1", port).await
}
