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
  and `:param{regex}` constraints. Matching is specificity-ordered
  segment-wise (static > regex-param > param > optional > wildcard),
  registration order tie-breaks; middleware stays outermost.
  `strict` mode (default on) distinguishes `/hello` from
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
returns the listener; `await server.start()` binds and blocks
until stopped (the main loop), `server.ready` resolves with the
bound port, `server.listen(port, host)` binds without blocking,
`server.stop()`,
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

## Declarative overlay: `serve` and `new Server(...)`

One options object compiles into a stack, and a server hosts it.
This is the whole surface — there is no separate definition layer
above the stack; routes close over whatever schema/data wiring the
caller already has.

```ts
import { serve, Server } from "@alloy-ts/net";

const server = serve({
  port: 0,                    // default 3000
  hostname: "127.0.0.1",      // alias: host
  middleware: [layer],        // first is outermost
  routes: {
    "/ping": (c) => c.text("pong"),
    "/users/:id": (c) => new Response(c.req.param("id")),
    "/status": () => new Response("OK"),    // factory per request
    "/posts": { GET: list, POST: create },  // per-method map
  },
  fetch: (c) => c.text("not found", 404),
  error: (error) => new Response("handled", { status: 500 }),
  timeoutMs: 5000,            // handler timeout budget
});
await server.ready;           // resolves with the bound port
server.listening; server.port; server.host; server.url;
server.reload({ routes });    // swap compiled stack, no rebind
await server.stop();          // alias: close()

const other = new Server(app);          // existing stack, or one handler
await other.listen(3000, "127.0.0.1");  // not listening until here
```

Semantics:

- `serve(options)` starts listening immediately (`start()`
  called for you, without blocking the caller) and returns the
  server; binding is async underneath, so `await server.ready`
  gives the bound port (needed with `port: 0`; before that,
  `server.port` is the configured port). The returned server is a
  real `Server` subclass instance.
- `new Server()`, `new Server(stackOrHandler, options?)`, and
  `new Server(options)` are not listening until
  `await server.start()` — manual and blocking: binds, then
  resolves only on `stop()`/`close()`, rejects on bind failure;
  the process stays alive while listening, and the server can be
  started again after stopping — or `listen(port, host)` /
  `listen({port, host})`, which binds without blocking and
  resolves with the bound port. Routes registered on the stack
  after construction still dispatch. `stack.serve(options)`
  returns the same `Server` class, so `instanceof Server` holds
  on every path. The same stack can back two servers with
  independent listeners.
- The server carries the application surface, delegating to its
  stack: `get`/`post`/`put`/`delete`/`patch`/`head`/`options`/
  `query`/`all`/`on`/`use`/`route`/`basePath`/`notFound`/
  `onError` (registration returns the server for chaining;
  `basePath` returns a prefixed Stack view, not a server),
  `fetch(request, env, ctx)` and `request(...)` for in-process
  dispatch with the same semantics as the wire path — so
  `export default server` works serverless, the platform calling
  `server.fetch`. Primary shape: construct, register,
  `await server.start()`.
- Handlers are Context-first: `(c, next) => c.text(...)`, with
  `c.req` unmodified (`c.req.param("id")`, `c.req.raw` the web
  `Request`). No augmented Request, no dual-use text/json. The
  raw `(request) => Response` shape exists only at the
  serverless fetch adapter boundary, `server.fetch(request, env,
  ctx)`. Error handlers are `(error, c)`.
- Matching is (path, method): a path matching only other methods
  answers `405` with `Allow` (synthesized `HEAD` after `GET`);
  `OPTIONS` undeclared is `405`, not auto-answered; `HEAD` falls
  back to `GET` when not declared, body stripped and stream
  cancelled. A body-bearing static `Response` route throws at
  compile time — use a factory handler; null-body static
  responses are cloned per request. `next()` must be awaited;
  detached `next()` rejects. `c.signal` is the framework-owned
  cancellation signal (deadline/disconnect), never the caller's
  request signal.
- Raw request paths with malformed percent escapes (incomplete
  escapes or non-hex digits) return `400 Bad Request` before
  route matching; valid percent-encoded path segments are decoded
  for route parameters.
- `HEAD` falls back to `GET` when no explicit HEAD route exists,
  suppresses and cancels the response body, preserves an explicitly
  supplied `Content-Length`, and never synthesizes that header.
- Option validation is fail-fast: unknown keys throw, deferred
  keys (`websocket`/`idleTimeout`/`tls`/`unix`) throw,
  `host`+`hostname` conflict throws, `timeoutMs` must be finite
  and `>= 0` (`0` disables), `port` an integer in range.
  Composition, outermost first: timeout, error boundary,
  middleware, router, `fetch` fallback.
- `fetch` is the fallback for unmatched routes (the stack's
  not-found handler, inside middleware). `error` is the error
  boundary. `middleware` entries are the same values `app.use`
  takes, including the `net.*` factories.
- `reload(patch)` is a generation transaction through the core
  ActiveSlot: merge against the retained snapshot, compile,
  publish; the listener never rebinds and in-flight requests
  drain on their generation through body completion. Per field:
  `undefined` keeps (declarative and imperative registrations
  preserved), `null` clears, a value sets — Set/Clear replaces
  the whole field, imperative entries included. Bound port/host
  cannot change (`port: 0` keeps the bound ephemeral port);
  pre-bind Set updates the configured bind. A bad patch leaves
  the old generation serving. Direct-stack servers throw on
  reload: no overlay base to merge against. Calls made during
  Binding or Stopping are applied in invocation order and coalesced
  into one final generation publication after the transition settles.
  Once a core reload has entered compilation, additional reload calls
  fail fast with `TransitionInProgress` until publication completes;
  this avoids deadlock when a build callback waits for a worker that
  attempts a nested reload on the same server. `server.stack` is a
  stable delegating handle: its identity survives reload, and
  registrations through a captured handle always target the
  latest generation.
- The low-level native listener also exposes `replaceStack(stack)`
  for explicit direct-generation replacement. It publishes the
  supplied Stack snapshot without an overlay merge; use
  `reload(patch)` for declarative overlay servers. This API is
  implemented and covered by the native server conformance tests.
- Also on the namespace: `net.serve`, `net.Server`.
  `compileServeOptions(options)` exposes the compiled stack.

Deferred, explicitly: websocket upgrade (needs a duplex channel
in the core, not an options field), `idleTimeout`, and `tls`
(listener configuration the native listener does not expose yet).
Passing any of them throws instead of being silently ignored.

Rust equivalent: `alloy_net::overlay::ServeOptions` — builder with
`route` / `route_response` / `route_methods` / `middleware` /
`fetch` / `error` / `timeout`, `compile()` into a `Stack`, and
`into_server(env)` hosting it on the native listener (not yet
listening; `start().await` blocks until shutdown). Use
`try_compile()` for fallible compilation; `try_compile_ref()`
remains a compatibility alias.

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
- The in-process `app.request()`/`fetch()` path adopts the
  JavaScript `Request` body stream as-is; dispatch never buffers
  it as a whole before the handler reads.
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

Duplicate routes: for the same pattern shape and method, the first registration runs first; a later duplicate is reached only if the earlier handler calls `next()`. Register a different pattern or reload with a replacement table to change a handler outright.
