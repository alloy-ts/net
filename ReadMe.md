# @alloy-ts/net

Application defines, stack routes, server listens, client calls.
A Hono-style stack implemented in Rust; the server is the listener
hosting it, the client is the same stack over a fetch transport. One platform-free core
runs in three places: as a native Rust server, inside Node through
N-API, and as a Cloudflare Worker compiled to WebAssembly.

Version `0.0.0` — pre-release, API may change.

## Architecture

The core knows nothing about sockets, Node, or Workers. Adapters on
the outside depend inward on the core; the core never imports them.

```text
        ┌─────────────────────────────────────────────┐
        │  Adapters (transport + timers)              │
        │                                             │
        │   NAPI JS Stack   Axum native   Worker     │
        │        │               │          (wasm32)  │
        │        └───────┬───────┴──────────┘         │
        │                ▼                            │
        │  Core: net::Stack                          │
        │  routing · middleware onion · Context       │
        │  dispatch · handler timeout                 │
        └─────────────────────────────────────────────┘
```

- **Core** (`src/net.rs`, `src/middleware.rs`, `src/router.rs`):
  routing, middleware, `Context`, dispatch, and the handler-timeout
  budget. No platform dependencies — it compiles for
  `wasm32-unknown-unknown`, which is the proof.
- **Adapters** supply transport and timers: the NAPI `Stack` class
  for Node, an Axum listener for native Rust, and a
  `#[event(fetch)]` entry for Cloudflare Workers.
- JavaScript/TypeScript source lives downstream with whoever uses
  the server. This repo ships Rust plus a thin re-export entry.

See [Servers and adapters](docs/server.md) and
[Middleware](docs/middleware.md) for details.

## Quick start: Rust

```rust
use alloy_net::middleware::{cors, logger, secure_headers, CorsOptions, SecureHeadersOptions};
use alloy_net::net::{Context, Next, Stack};

#[derive(Default)]
struct Env;

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let app = Stack::new();
    let stack = logger(|line| eprintln!("{line}"))
        .then(cors(CorsOptions::default()))
        .then(secure_headers(SecureHeadersOptions::default()));
    app.layer("/*", stack);
    app.get("/ping", |c: Context<Env>, _next: Next<Env>| async move {
        Ok(c.text("pong", 200))
    });
    alloy_net::native::serve(app, Env, "127.0.0.1", 3000).await
}
```

Runnable examples:

```sh
cargo run --example net_server      # Hono-style API + middleware, PORT env
cargo run --example static_server   # static files, [dir] arg, PORT env
```

## Quick start: JavaScript

```ts
import { Stack, net } from "@alloy-ts/net";

const app = new Stack({ timeoutMs: 5000 });
app.use("/*", net.cors({ origin: "https://example.com" }));
app.use("/*", net.secureHeaders());
app.get("/ping", (c) => c.text("pong"));
app.get("/posts/:id", (c) => c.text(c.req.param("id")));
app.post("/posts", async (c) => c.json({ created: (await c.req.json()).title }, 201));
await app.serve({ port: 3000 }).start();
```

The API mirrors Hono: `use`/`get`/`post`/`put`/`patch`/`delete`/
`all`/`on`, `route`, `basePath`, `mount`, `notFound`, `onError`,
`request()` for in-process tests, `fetch()` as a Fetch handler, and
`app.serve({port, host})` returns a `Server` listener;
`await server.start()` is manual and blocking — it binds, then
resolves only when the server is stopped, so it is the main loop
(`server.ready` gives the bound port, `server.listen()` binds
without blocking). A `Server` also carries the application
surface itself: `new Server()`, register `get`/`use`/`route`/…
directly on it, `export default server` for serverless
(`server.fetch(request, env, ctx)`), then `await server.start()`. `new Client({baseUrl, middleware})`
is the caller half: a stack whose innermost handler is fetch. `c.req.raw` is a real Web `Request`; the exported
`Request`/`Response`/`File`/`Blob` are subclasses of the global
built-ins, defined in Rust. All native exports also live under the
`net` namespace (`net.Stack`, `net.cors`, …).

The same stack declaratively, with `serve` / `new Server(...)`:

```ts
import { serve, Server } from "@alloy-ts/net";

const server = serve({
  port: 3000,
  middleware: [/* layers, first is outermost */],
  routes: {
    "/ping": (c) => c.text("pong"),
    "/users/:id": (c) => new Response(c.req.param("id")),
    "/status": () => new Response("OK"),
    "/posts": { GET: listPosts, POST: createPost },
  },
  fetch: (c) => c.text("not found", 404),
  error: (error) => new Response("handled", { status: 500 }),
});
await server.ready;          // bound port; binding is async
server.reload({ routes });   // swap routes, listener stays bound
await server.stop();

// Or host an existing stack / single handler, listen when ready:
const other = new Server(app);
await other.listen(3000, "127.0.0.1");
```

Routes compile into a stack internally; handlers are
Context-first, `(c) => c.text(...)`, with `c.req` unmodified.
`serve(options)` starts listening immediately (`start()` called
for you, without blocking the caller).
There is no separate definition layer: routes close over whatever
schema/data wiring the caller already has.

Build the native package first, then run the example:

```sh
npm install
npm run build
node --import @oxc-node/core/register examples/server.ts
```

## Quick start: Cloudflare Worker

`examples/worker/` is a standalone crate with the same routes on the
wasm32 adapter. Bindings are reachable in handlers as `c.env`.

```sh
cd examples/worker
npx wrangler dev --local
```

The build uses `worker-build` (see `wrangler.toml`); no deployment
is configured.

## Middleware

Middleware are values: `Middleware<E> = Endo<HandlerFn<E>>`, composed
with `then`/`compose` and registered with `app.layer(path, mw)` or
`app.use_(path, mw)`. Built-ins — cors, logger, etag,
secure-headers, basic/bearer auth, request-id, body-limit — are
platform-free and run identically on every adapter; `serve_static`
is native-only. JavaScript gets the same built-ins as `net.*`
factories. See [Middleware](docs/middleware.md).

## Handler timeout

Opt-in, off by default. A handler that exceeds the budget gets a
`504 Gateway Timeout` and its late result is discarded:

- Rust: `app.timeout(Some(Duration::from_secs(5)))`
- JavaScript: `new Stack({ timeoutMs: 5000 })`

## Bodies and streaming

A body is either buffered or a stream. The core (`src/body.rs`)
knows only bytes: an adapter supplies the source of a stream and
the sink it is written to.

- The Axum adapter (native Rust, and the Node listener) hands the
  request body to the handler as a stream and writes the response
  body as it is produced. The Worker adapter does the same over a
  web `ReadableStream`.
- In JavaScript, a handler returns a stream with `c.body(stream)`
  or `new Response(stream)`; the response body is a
  `ReadableStream`, and the listener writes it chunk by chunk.
- Server-sent events: `streamSSE(c, async (s) => s.writeSSE({...}))`
  in JavaScript, `alloy_net::sse` in Rust. The framing lives in the
  core, so both produce the same bytes on the wire.
- `Endo<Stream>` is the byte-stream transform shape, the twin of
  `Endo<Handler>`: a value applied to a stream chunk by chunk.

See [Servers and adapters](docs/server.md) for the caps and the
per-adapter semantics.

## Limits

- Buffered bodies are capped at 16 MiB; a streamed request body
  fails the stream once it passes the cap.
- No websocket upgrade in the core yet; `serve({websocket})`,
  `idleTimeout`, and `tls` options throw rather than being ignored.
- The JavaScript constructor still accepts legacy `routes`/`fetch`
  options as a fallback when no registered route matches. Prefer
  registered routes.

## Development

```sh
npm run build                          # native addon + JS entry
cargo test --lib                       # Rust core tests
npx vp test --run --maxWorkers=1       # JS test suite
cargo check --target wasm32-unknown-unknown --lib   # core stays platform-free
```
