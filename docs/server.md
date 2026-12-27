# Stack, server, client

Application defines, stack routes, server listens, client calls.
The stack is the composed handler; a server hosts it on a listener;
a client is the same stack shape with transport (fetch) innermost
instead of a route table.

One core, three adapters. The core (`net::Stack`) owns routing,
middleware, `Context`, dispatch, and the handler-timeout budget.
Each adapter only converts between its platform's request/response
types and the core's buffered types, and supplies a timer when a
timeout is configured.

| Adapter | Entry point | Transport |
| --- | --- | --- |
| Native Rust | `alloy_net::native::serve(app, env, host, port)` | Axum listener |
| Node (N-API) | `new Stack(options)`, `await app.serve({port}).start()` | Axum listener, JS handlers |
| Cloudflare Worker | `alloy_net::worker::dispatch(&app, req, env)` | `#[event(fetch)]`, wasm32 |

## Core API

Registration mirrors Hono in both Rust and JavaScript:

- Verbs: `get`/`post`/`put`/`patch`/`delete`/`head`/`options`/
  `query`, plus `all` and `on(methods, paths, …)` for custom
  methods such as `QUERY` and `PURGE`.
- Patterns: static segments, `:param`, `:param?`, `*` wildcards,
  and `:param{regex}` constraints. Registration order is match
  order. `strict` mode (default on) distinguishes `/hello` from
  `/hello/`.
- Grouping: `use`/`use_` middleware, `route(prefix, sub_app)`,
  `basePath`/`base_path`, `mount` (JavaScript), `notFound`/
  `not_found`, `onError`/`on_error` with sub-app error boundaries.
- Context: `c.req.param/query/header`, `c.text/json/html/
  redirect`, `c.status`, `c.header`, `c.set`/`c.get` variables,
  `c.env` bindings. In JavaScript, `c.req.raw` is a Web `Request`.
- In-process dispatch for tests: `app.request(...)` and
  `app.fetch(request, env, ctx)` in JavaScript;
  `app.dispatch(request, env)` in Rust.

The environment type `E` is the caller's choice: a config struct
natively, the bindings object in JavaScript, and `worker::Env`
itself in a Worker, so bindings are reachable as `c.env`.

## Native Rust

```sh
cargo run --example net_server      # PORT env, default 3000
cargo run --example static_server   # [dir] arg, default examples/static
```

`native::serve` binds and serves until the process ends;
`native::serve_with_shutdown` takes a shutdown future and drains
gracefully. `native::router` exposes the app as an `axum::Router`
for hosts that compose their own listener.

`static_server` canonicalizes and confines paths to the chosen
directory, so `..` and symlink escapes return 404. The reusable
form is the `serve_static` middleware (native only, see
[Middleware](middleware.md)).

## Node

Build the native package, then run the examples:

```sh
npm run build
node --import @oxc-node/core/register examples/server.ts
node --import @oxc-node/core/register examples/server-static.ts
```

Stack constructor options include `strict`, `router`
(`RegExpRouter`/`TrieRouter`/`SmartRouter`), `getPath`, and
`timeoutMs`. `app.serve({port, host})` (or `new Server(app, {port, host})`)
returns the listener; `await server.start()` binds it, `server.stop()`,
`server.listening`, `server.port`, `server.host` are its surface;
`app.request()` and `app.fetch()` dispatch in-process without one.

All native exports live under the `net` namespace
(`import { Stack, net } from "@alloy-ts/net"`); top-level names
are re-exported for convenience. The exported
`Request`/`Response`/`File`/`Blob`/`Headers`/`fetch` are Web
facades defined in Rust as subclasses of the global built-ins, so
`instanceof` checks against the globals hold.

Legacy `routes`/`fetch` constructor options are still accepted as
a fallback consulted only when no registered route or middleware
matches. New code should register routes.

## Declarative overlay: `serve` and `createServer`

One options object compiles into a stack, and a server hosts it.
This is the whole surface — there is no separate definition layer
above the stack; routes close over whatever schema/data wiring the
caller already has.

```ts
import { serve, createServer } from "@alloy-ts/net";

const server = serve({
  port: 0,                    // default 3000
  hostname: "127.0.0.1",      // alias: host
  middleware: [layer],        // first is outermost
  routes: {
    "/ping": (c) => c.text("pong"),
    "/users/:id": (request) => new Response(request.params.id),
    "/status": new Response("OK"),          // static, cloned per request
    "/posts": { GET: list, POST: create },  // per-method map
  },
  fetch: (request) => new Response("not found", { status: 404 }),
  error: (error) => new Response("handled", { status: 500 }),
  timeoutMs: 5000,            // handler timeout budget
});
await server.ready;           // resolves with the bound port
server.listening; server.port; server.host; server.url;
server.reload({ routes });    // swap compiled stack, no rebind
await server.stop();          // alias: close()

const other = createServer(app);        // existing stack, or one handler
await other.listen(3000, "127.0.0.1");  // not listening until here
```

Semantics:

- `serve(options)` starts listening immediately and returns the
  server; binding is async underneath, so `await server.ready`
  gives the bound port (needed with `port: 0`). The returned server
  is a real `Server` subclass instance.
- `createServer(stackOrHandler, options?)` returns a server that
  is not listening until `listen(port, host)` (or
  `listen({port, host})`). Routes registered on the stack after
  `createServer` still dispatch.
- Handler argument: the web `Request`, augmented with `params`
  and the Context surface (`req`, `env`, `text`, `json`, `html`,
  `status`, `header`, `set`, `get`, `notFound`, `res`). Both
  `(request) => new Response(...)` and `(c) => c.text(...)` work;
  the full Context is the third argument. `request.text()` /
  `request.json()` with no argument read the body, with an
  argument they build a response. `request.redirect` stays the
  Request's own property; use the Context for redirect responses.
- `fetch` is the fallback for unmatched routes (the stack's
  not-found handler, inside middleware). `error` is the error
  boundary. `middleware` entries are the same values `app.use`
  takes, including the `net.*` factories.
- `reload(options)` merges over the previous options and swaps
  the compiled stack behind the listener; port/host cannot change
  there. In-process dispatch: `server.fetch(request)`.
- Also on the namespace: `net.serve`, `net.createServer`.
  `compileServeOptions(options)` exposes the compiled stack.

Deferred, explicitly: websocket upgrade (needs a duplex channel
in the core, not an options field), `idleTimeout`, and `tls`
(listener configuration the native listener does not expose yet).
Passing any of them throws instead of being silently ignored.

Rust equivalent: `alloy_net::overlay::ServeOptions` — builder with
`route` / `route_response` / `route_methods` / `middleware` /
`fetch` / `error` / `timeout`, `compile()` into a `Stack`, and
`into_server(env)` hosting it on the native listener (not yet
listening; call `start()`).

## Cloudflare Worker

`examples/worker/` is a standalone crate: the same routes as
`net_server.rs`, entered through `#[event(fetch)]` and
`alloy_net::worker::dispatch`. It builds with `worker-build`
(see its `wrangler.toml`).

```sh
cd examples/worker
npx wrangler dev --local
```

Check the core stays platform-free at any time:

```sh
cargo check --target wasm32-unknown-unknown --lib
```

## Handler timeout

Opt-in and off by default, because a default would break
legitimate long handlers. The budget covers the whole dispatch,
including middleware and error handlers; on expiry the response
is `504 Gateway Timeout`, the late handler result is discarded,
and per-request state is cleaned up.

- Rust: `app.timeout(Some(Duration::from_secs(5)))` — the core
  races dispatch against a timer future supplied by the adapter
  (tokio natively, `setTimeout` in a Worker).
- JavaScript: `new Stack({ timeoutMs: 5000 })` (alias `timeout`,
  milliseconds; non-positive disables).

## Bodies

A body is either buffered (`Body::Buffered`) or a stream
(`Body::Stream`). The core moves bytes; the adapters supply the
source of a stream and the sink it is written to.

- Buffered bodies are capped at 16 MiB; a request that declares
  more gets `413`, and a streamed request that grows past the cap
  fails the stream while it is read.
- The Axum adapter (native Rust and the Node listener) hands the
  request body to the handler as a stream and writes the response
  body as the handler produces it: nothing is held in memory as a
  whole. The Worker adapter does the same over a web
  `ReadableStream`.
- The in-process `app.request()` path buffers the request body: a
  JavaScript `Request` carries its body as bytes.
- `body_limit` rejects a request whose declared length or buffered
  body is over the limit. A streamed body with no declared length is
  skipped: the adapter's cap covers it.
- `etag` needs the whole body to build a validator, so it skips a
  streamed response: no `etag`, no `304`.
- The handler timeout covers the dispatch, up to the response head.
  A streamed body is written after that, so the Axum adapter stops
  the stream when the budget runs out.

## Limits

- No websocket upgrade in the core yet (see overlay deferrals).
- A JavaScript handler that blocks the JS thread cannot be
  preempted by the timeout; only its eventual result is discarded.

## MCP routes in a Rust host

Build with `cargo build --features mcp` to enable the optional
`tower-mcp` integration. `McpServer::new(mcp_router).into_router()`
mounts streamable HTTP at `/mcp` and WebSocket at `/mcp/ws` as an
ordinary `axum::Router`. A Rust host can pass it to
`Stack::start_with_router(...)` or call
`Stack::start_with_mcp(...)`. The JavaScript `Stack.start()`
call does not install MCP routes.
