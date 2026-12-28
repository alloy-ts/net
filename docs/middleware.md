# Middleware

Middleware wraps handlers like an onion: it runs on the way in,
calls the inner handler, and can post-process the response on the
way out — or short-circuit with its own response.

## The Endo model

A middleware is a function from handler to handler, an
endomorphism:

```rust
pub type Middleware<E> = Endo<HandlerFn<E>>;
```

Endomorphisms form a monoid under composition: `Endo::identity()`
is the unit and composition is associative. A stack of middleware
is therefore a value — build it, name it, test it, reuse it —
independent of any server, then register it as one layer.

The same shape covers streams: `Endo<Stream>` is a byte-stream
transform, applied chunk by chunk as the body is written. That is
the shape compression will use later; no compression dependency is
taken yet, the transform is proved with `Endo::uppercase()` and
`Endo::count_chunks()`.

Composition order is pinned: `a.compose(b)` is `a ∘ b`, so **a is
outermost** (first on the way in, last on the way out).
`a.then(b)` is the pipeline spelling of the same stack, read in
registration order:

```rust
use alloy_net::middleware::{cors, logger, secure_headers, CorsOptions, SecureHeadersOptions};

let stack = logger(|line| eprintln!("{line}"))
    .then(cors(CorsOptions::default()))
    .then(secure_headers(SecureHeadersOptions::default()));
app.layer("/*", stack);
```

Registration keeps Hono semantics: `app.layer(path, mw)` and
`app.use_(path, mw)` are equivalent, the first registered layer is
outermost, and closure middleware calling `next.run(c)` composes
with Endo values in the same chain.

Custom middleware is built with `wrap`, a function of context and
inner handler:

```rust
use alloy_net::middleware::{wrap, HandlerFn};
use alloy_net::net::{Context, Handler, Next};

let timing = wrap(|c: Context<Env>, inner: HandlerFn<Env>| async move {
    let response = inner.call(c, Next::empty()).await?;
    Ok(response.header("x-served-by", "net"))
});
```

## Built-ins

All built-ins except `serve_static` are platform-free: the same
code runs under Node, native Rust, and Workers.

| Rust                                   | JavaScript                  | Notes                                                                                                                                                                                                                                                                          |
| -------------------------------------- | --------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `cors(CorsOptions)`                    | `net.cors(options)`         | Preflight `OPTIONS` short-circuits with 204. With credentials, only an explicit origin allowlist is reflected — never `*`, and a wildcard/`origin`-less config with credentials fails closed (no CORS headers) instead of reflecting arbitrary origins. `Vary: Origin` is set. |
| `logger(sink)`                         | `net.logger(sink?)`         | `<-- METHOD path` / `--> METHOD path status` lines to a callback; no I/O in core. JS default sink is stderr.                                                                                                                                                                   |
| `etag(EtagOptions)`                    | `net.etag(weak?)`           | Weak/strong validators, `If-None-Match` weak comparison → 304. Applies to 200 GET/HEAD; skipped when `Range` is present, and skipped for a streamed response: a validator covers the whole body.                                                                               |
| `secure_headers(SecureHeadersOptions)` | `net.secureHeaders()`       | Hono's default header set; each field can be omitted.                                                                                                                                                                                                                          |
| `basic_auth(user, pass)`               | `net.basicAuth(user, pass)` | Constant-time credential comparison. `basic_auth_with` takes a verifier closure.                                                                                                                                                                                               |
| `bearer_auth(token)`                   | `net.bearerAuth(token)`     | Constant-time token comparison. `bearer_auth_with` takes a verifier closure.                                                                                                                                                                                                   |
| `request_id()`                         | `net.requestId()`           | Echoes or generates `x-request-id`; also stored as a typed context variable in Rust.                                                                                                                                                                                           |
| `body_limit(bytes)`                    | `net.bodyLimit(bytes)`      | `413` when the declared or buffered body exceeds the limit. A streamed body with no declared length is skipped: the adapter's cap covers it.                                                                                                                                   |
| `serve_static(root)`                   | —                           | Native only (filesystem). Canonicalizes and confines paths to `root`; directory requests serve `index.html`; misses fall through.                                                                                                                                              |

JavaScript factories return middleware values usable directly:

```ts
import { Stack, net } from "@alloy-ts/net";

const app = new Stack();
app.use("/*", net.cors({ origin: "https://example.com", maxAge: 600 }));
app.use("/*", net.secureHeaders());
app.use("/*", net.requestId());
app.use("/api/*", net.bearerAuth(process.env.TOKEN));
app.get("/hello", (c) => c.text("hello"));
```

## Auth libraries downstream (BetterAuth)

Auth frameworks that expose a Fetch handler mount directly,
because `c.req.raw` is a Web `Request`. With BetterAuth in a
Node app:

```ts
import { Stack } from "@alloy-ts/net";
import { auth } from "./auth"; // your BetterAuth instance

const app = new Stack();
app.on(["GET", "POST"], "/api/auth/*", (c) => auth.handler(c.req.raw));

app.use("/api/*", async (c, next) => {
  const session = await auth.api.getSession({ headers: c.req.raw.headers });
  if (!session) return c.json({ error: "unauthorized" }, 401);
  c.set("user", session.user);
  await next();
});
app.get("/api/me", (c) => c.json({ email: c.get("user").email }));
await app.serve({ port: 3000 }).start();
```

This pattern is verified locally end to end: sign-up, session
cookie, protected route, sign-out. Multiple `Set-Cookie` headers
survive dispatch as distinct headers. It is JavaScript/Node only —
BetterAuth is a TypeScript library; native Rust and Worker apps
use the built-in auth middleware or their own session layer.

## Not built in (yet)

- Compression middleware: the shape is there (`Endo<Stream>`, the
  byte-stream transform), but no compression dependency is taken
  yet. `Endo::uppercase()` and `Endo::count_chunks()` prove the
  shape.
- Cache middleware: same story as compression.
- CSRF and JWT verification: not in core; JWT needs a crypto
  dependency decision first.
- Static files in Workers/JavaScript: `serve_static` needs a
  filesystem, so it is native-only.
