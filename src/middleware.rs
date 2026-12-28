//! Onion middleware as endomorphisms: `Middleware<E> = Endo<HandlerFn<E>>`.
//!
//! [`Endo`] itself lives in [`crate::endo`], next to the other shape
//! it takes: `Endo<Stream>`, the byte-stream transform.
//!
//! A middleware is a function from handler to handler. Endomorphisms
//! form a monoid under composition — [`Endo::identity`] is the unit,
//! [`Endo::compose`] is associative — so a stack of middleware is a
//! value that can be built, named, tested and reused independently of
//! any server, then folded over the terminal handler at dispatch.
//!
//! Composition order is mathematical: `a.compose(b)` is `a ∘ b`, so
//! `b` wraps the handler first and `a` is outermost (runs first on the
//! way in, last on the way out). [`Endo::then`] is the pipeline
//! spelling: `a.then(b)` means `a` outermost, then `b` — registration
//! order. Both are pinned by tests.
//!
//! Registration keeps Hono semantics: `app.layer("/*", cors(...))` and
//! `app.use_("/*", cors(...))` are equivalent, and the first
//! registered layer is outermost, exactly like `use_` handlers.
//!
//! Everything here is platform-free (no new dependencies) and compiles
//! for wasm32: the same built-ins run under NAPI, Axum and Workers.
//! Filesystem middleware (`serve_static`) lives in the native adapter
//! (`crate::serve_static`), never in this module.

use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub use crate::endo::Endo;
use crate::net::{
    Context, Handler, HandlerFuture, LockRecover, Next, Response, Result, Stack, valid_header,
};

/// A handler as a value: the thing middleware transforms.
pub type HandlerFn<E> = Arc<dyn Handler<E>>;

/// Onion middleware: an endomorphism on handlers.
pub type Middleware<E> = Endo<HandlerFn<E>>;

/// The rest of the chain, reified as a handler value so an [`Endo`]
/// can wrap it. The `Next` it is later called with is ignored: the
/// chain continuation is already captured.
struct NextAsHandler<E> {
    next: Mutex<Option<Next<E>>>,
}

impl<E: Send + Sync + 'static> Handler<E> for NextAsHandler<E> {
    fn call(&self, ctx: Context<E>, _next: Next<E>) -> HandlerFuture<'_, Result<Response>> {
        let next = self.next.lock_recover().take();
        Box::pin(async move {
            match next {
                Some(next) => Ok(next.run(ctx).await),
                // Wrapped handler invoked twice: chain already consumed.
                None => Ok(ctx.not_found()),
            }
        })
    }
}

impl<E: Send + Sync + 'static> Handler<E> for Middleware<E> {
    /// A middleware value is itself a handler: it wraps the rest of
    /// the chain and invokes the result. This is what makes
    /// `app.use_("/*", cors(...))` work with identical semantics to
    /// a closure middleware calling `next.run(c)`.
    fn call(&self, ctx: Context<E>, next: Next<E>) -> HandlerFuture<'_, Result<Response>> {
        let inner: HandlerFn<E> = Arc::new(NextAsHandler {
            next: Mutex::new(Some(next)),
        });
        let wrapped = self.apply(inner);
        Box::pin(async move { wrapped.call(ctx, Next::empty()).await })
    }
}

impl<E: Send + Sync + 'static> Stack<E> {
    /// Register a middleware value at `path`. Equivalent to
    /// `use_(path, middleware)`; first registered is outermost.
    pub fn layer(&self, path: &str, middleware: Middleware<E>) -> Self {
        self.use_(path, middleware)
    }
}

/// Build a middleware from a function of context and inner handler.
/// The function may short-circuit (return a response without calling
/// `inner`), call `inner` and post-process its response, or both —
/// the onion legs. This is how every built-in below is defined, and
/// how downstream Rust middleware should be too.
#[cfg(not(target_arch = "wasm32"))]
pub fn wrap<E, F, Fut>(f: F) -> Middleware<E>
where
    E: Send + Sync + 'static,
    F: Fn(Context<E>, HandlerFn<E>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Response>> + Send + 'static,
{
    let f = Arc::new(f);
    Endo::new(move |inner: HandlerFn<E>| {
        let f = f.clone();
        Arc::new(move |ctx: Context<E>, _next: Next<E>| f(ctx, inner.clone())) as HandlerFn<E>
    })
}

/// Build a middleware from a function of context and inner handler.
/// (wasm32: handler futures are local, not `Send`.)
#[cfg(target_arch = "wasm32")]
pub fn wrap<E, F, Fut>(f: F) -> Middleware<E>
where
    E: Send + Sync + 'static,
    F: Fn(Context<E>, HandlerFn<E>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Response>> + 'static,
{
    let f = Arc::new(f);
    Endo::new(move |inner: HandlerFn<E>| {
        let f = f.clone();
        Arc::new(move |ctx: Context<E>, _next: Next<E>| f(ctx, inner.clone())) as HandlerFn<E>
    })
}

async fn call_inner<E: Send + Sync + 'static>(
    inner: &HandlerFn<E>,
    ctx: Context<E>,
) -> Result<Response> {
    inner.call(ctx, Next::empty()).await
}

fn set_response_header(response: &mut Response, name: &str, value: &str) {
    if !valid_header(name, value) {
        return;
    }
    response
        .headers
        .retain(|(key, _)| !key.eq_ignore_ascii_case(name));
    response.headers.push((name.to_owned(), value.to_owned()));
}

fn append_vary(response: &mut Response, value: &str) {
    if !valid_header("vary", value) {
        return;
    }
    if let Some((_, existing)) = response
        .headers
        .iter_mut()
        .find(|(key, _)| key.eq_ignore_ascii_case("vary"))
    {
        if !existing
            .split(',')
            .any(|part| part.trim().eq_ignore_ascii_case(value))
        {
            existing.push_str(", ");
            existing.push_str(value);
        }
    } else {
        response.headers.push(("vary".to_owned(), value.to_owned()));
    }
}

// ---------------------------------------------------------------------
// CORS
// ---------------------------------------------------------------------

/// CORS options. Defaults mirror Hono's `cors()`:
/// any origin (`*`), the usual methods, request headers reflected.
#[derive(Clone, Debug)]
pub struct CorsOptions {
    /// Allowed origins. `None` (or a list containing only `"*"`)
    /// allows any origin as `*` — but only without credentials.
    /// With `allow_credentials`, a wildcard never reflects the
    /// request origin: credentials require a non-empty explicit origin
    /// allowlist without `*`; invalid configurations are rejected when
    /// the middleware is constructed.
    pub origin: Option<Vec<String>>,
    pub allow_methods: Vec<String>,
    /// `None` reflects `Access-Control-Request-Headers`.
    pub allow_headers: Option<Vec<String>>,
    pub expose_headers: Vec<String>,
    pub allow_credentials: bool,
    pub max_age: Option<u64>,
}

impl Default for CorsOptions {
    fn default() -> Self {
        Self {
            origin: None,
            allow_methods: ["GET", "HEAD", "PUT", "POST", "DELETE", "PATCH", "OPTIONS"]
                .iter()
                .map(|method| method.to_string())
                .collect(),
            allow_headers: None,
            expose_headers: Vec::new(),
            allow_credentials: false,
            max_age: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CorsConfigError(&'static str);

impl std::fmt::Display for CorsConfigError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for CorsConfigError {}

/// Construct CORS middleware after validating its origin/credentials policy.
pub fn try_cors<E: Send + Sync + 'static>(
    options: CorsOptions,
) -> std::result::Result<Middleware<E>, CorsConfigError> {
    let has_invalid_origin = match options.origin.as_ref() {
        None => true,
        Some(origins) => origins.is_empty() || origins.iter().any(|origin| origin == "*"),
    };
    if options.allow_credentials && has_invalid_origin {
        return Err(CorsConfigError(
            "CORS with credentials requires an explicit non-wildcard origin allowlist",
        ));
    }
    Ok(cors_unchecked(options))
}

/// Construct CORS middleware. Invalid credentialed wildcard/missing-origin
/// configurations panic; use [`try_cors`] when the error should be handled.
pub fn cors<E: Send + Sync + 'static>(options: CorsOptions) -> Middleware<E> {
    try_cors(options).unwrap_or_else(|error| panic!("{error}"))
}

fn cors_unchecked<E: Send + Sync + 'static>(options: CorsOptions) -> Middleware<E> {
    wrap(move |ctx: Context<E>, inner: HandlerFn<E>| {
        let options = options.clone();
        async move {
            let request_origin = ctx.req.header("origin").map(str::to_owned);
            let allowed_origin = match (&options.origin, &request_origin) {
                // Explicit allowlist match: reflect that exact origin.
                // This is the only path that may carry credentials.
                (Some(list), Some(origin))
                    if origin != "*" && list.iter().any(|allowed| allowed == origin) =>
                {
                    Some(origin.clone())
                }
                // Wildcard (`None` or "*") without credentials: "*".
                (None, _) if !options.allow_credentials => Some("*".to_owned()),
                (Some(list), _)
                    if !options.allow_credentials && list.iter().any(|allowed| allowed == "*") =>
                {
                    Some("*".to_owned())
                }
                _ => None,
            };
            let is_preflight = ctx.req.method.eq_ignore_ascii_case("OPTIONS")
                && ctx.req.header("access-control-request-method").is_some();
            if is_preflight {
                // Preflight never reaches the handler.
                let mut response = Response::new(204, Vec::new());
                if let Some(origin) = &allowed_origin {
                    set_response_header(&mut response, "access-control-allow-origin", origin);
                    set_response_header(
                        &mut response,
                        "access-control-allow-methods",
                        &options.allow_methods.join(", "),
                    );
                    let allow_headers = match &options.allow_headers {
                        Some(headers) => Some(headers.join(", ")),
                        None => ctx
                            .req
                            .header("access-control-request-headers")
                            .map(str::to_owned),
                    };
                    if let Some(headers) = allow_headers {
                        set_response_header(
                            &mut response,
                            "access-control-allow-headers",
                            &headers,
                        );
                    }
                    if options.allow_credentials {
                        set_response_header(
                            &mut response,
                            "access-control-allow-credentials",
                            "true",
                        );
                    }
                    if let Some(max_age) = options.max_age {
                        set_response_header(
                            &mut response,
                            "access-control-max-age",
                            &max_age.to_string(),
                        );
                    }
                }
                append_vary(&mut response, "Origin");
                append_vary(&mut response, "Access-Control-Request-Headers");
                return Ok(response);
            }
            let mut response = call_inner(&inner, ctx).await?;
            if let Some(origin) = &allowed_origin {
                set_response_header(&mut response, "access-control-allow-origin", origin);
                if options.allow_credentials {
                    set_response_header(&mut response, "access-control-allow-credentials", "true");
                }
                if !options.expose_headers.is_empty() {
                    set_response_header(
                        &mut response,
                        "access-control-expose-headers",
                        &options.expose_headers.join(", "),
                    );
                }
            }
            append_vary(&mut response, "Origin");
            Ok(response)
        }
    })
}

// ---------------------------------------------------------------------
// Logger
// ---------------------------------------------------------------------

/// Log one line on entry (`<-- METHOD path`) and one on exit
/// (`--> METHOD path status`) to `sink`. The sink is the adapter's
/// choice (stderr natively, `console.log` on Workers, a Vec in
/// tests); the core does no I/O and reads no clock, so no duration
/// is reported — wrap with a downstream timer if needed.
pub fn logger<E: Send + Sync + 'static>(
    sink: impl Fn(String) + Send + Sync + 'static,
) -> Middleware<E> {
    let sink = Arc::new(sink);
    wrap(move |ctx: Context<E>, inner: HandlerFn<E>| {
        let sink = sink.clone();
        async move {
            let method = ctx.req.method.clone();
            let path = ctx.req.path.clone();
            sink(format!("<-- {method} {path}"));
            let response = call_inner(&inner, ctx).await?;
            sink(format!("--> {method} {path} {}", response.status));
            Ok(response)
        }
    })
}

// ---------------------------------------------------------------------
// ETag
// ---------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
pub struct EtagOptions {
    /// Weak validator (`W/"..."`, the Hono default) or strong.
    pub weak: bool,
}

impl Default for EtagOptions {
    fn default() -> Self {
        Self { weak: true }
    }
}

/// FNV-1a 64-bit: small, deterministic, platform-free. An ETag needs
/// change detection, not collision resistance.
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

pub fn etag<E: Send + Sync + 'static>(options: EtagOptions) -> Middleware<E> {
    wrap(move |ctx: Context<E>, inner: HandlerFn<E>| async move {
        let if_none_match = ctx.req.header("if-none-match").map(str::to_owned);
        let cacheable_method = (ctx.req.method.eq_ignore_ascii_case("GET")
            || ctx.req.method.eq_ignore_ascii_case("HEAD"))
            // Range responses are partial; a whole-body validator
            // would be wrong. Skip (reported gap: no range support).
            && ctx.req.header("range").is_none();
        let mut response = call_inner(&inner, ctx).await?;
        if !cacheable_method || response.status != 200 {
            return Ok(response);
        }
        // A validator covers the whole body. A streamed body is not in
        // memory, so this middleware skips it: no etag, no 304.
        let Some(body) = response.body.as_bytes() else {
            return Ok(response);
        };
        let tag = format!("{:x}-{:x}", fnv1a(body), body.len());
        let etag = if options.weak {
            format!("W/\"{tag}\"")
        } else {
            format!("\"{tag}\"")
        };
        if let Some(candidates) = &if_none_match {
            let matched = candidates.split(',').any(|candidate| {
                let candidate = candidate.trim();
                candidate == "*"
                    || candidate.trim_start_matches("W/") == etag.trim_start_matches("W/")
            });
            if matched {
                response.status = 304;
                response.body = crate::body::Body::empty();
                response.headers.retain(|(key, _)| {
                    !key.eq_ignore_ascii_case("content-type")
                        && !key.eq_ignore_ascii_case("content-length")
                });
                set_response_header(&mut response, "etag", &etag);
                return Ok(response);
            }
        }
        set_response_header(&mut response, "etag", &etag);
        Ok(response)
    })
}

// ---------------------------------------------------------------------
// Secure headers
// ---------------------------------------------------------------------

/// Secure response headers, Hono `secureHeaders()` defaults. Each
/// field is `Some(value)` to set or `None` to omit.
#[derive(Clone, Debug)]
pub struct SecureHeadersOptions {
    pub cross_origin_opener_policy: Option<String>,
    pub cross_origin_resource_policy: Option<String>,
    pub origin_agent_cluster: Option<String>,
    pub referrer_policy: Option<String>,
    pub strict_transport_security: Option<String>,
    pub x_content_type_options: Option<String>,
    pub x_dns_prefetch_control: Option<String>,
    pub x_download_options: Option<String>,
    pub x_frame_options: Option<String>,
    pub x_permitted_cross_domain_policies: Option<String>,
    pub x_xss_protection: Option<String>,
}

impl Default for SecureHeadersOptions {
    fn default() -> Self {
        let some = |value: &str| Some(value.to_owned());
        Self {
            cross_origin_opener_policy: some("same-origin"),
            cross_origin_resource_policy: some("same-origin"),
            origin_agent_cluster: some("?1"),
            referrer_policy: some("no-referrer"),
            strict_transport_security: some("max-age=15552000; includeSubDomains"),
            x_content_type_options: some("nosniff"),
            x_dns_prefetch_control: some("off"),
            x_download_options: some("noopen"),
            x_frame_options: some("SAMEORIGIN"),
            x_permitted_cross_domain_policies: some("none"),
            x_xss_protection: some("0"),
        }
    }
}

pub fn secure_headers<E: Send + Sync + 'static>(options: SecureHeadersOptions) -> Middleware<E> {
    wrap(move |ctx: Context<E>, inner: HandlerFn<E>| {
        let options = options.clone();
        async move {
            let mut response = call_inner(&inner, ctx).await?;
            let headers: [(&str, &Option<String>); 11] = [
                (
                    "cross-origin-opener-policy",
                    &options.cross_origin_opener_policy,
                ),
                (
                    "cross-origin-resource-policy",
                    &options.cross_origin_resource_policy,
                ),
                ("origin-agent-cluster", &options.origin_agent_cluster),
                ("referrer-policy", &options.referrer_policy),
                (
                    "strict-transport-security",
                    &options.strict_transport_security,
                ),
                ("x-content-type-options", &options.x_content_type_options),
                ("x-dns-prefetch-control", &options.x_dns_prefetch_control),
                ("x-download-options", &options.x_download_options),
                ("x-frame-options", &options.x_frame_options),
                (
                    "x-permitted-cross-domain-policies",
                    &options.x_permitted_cross_domain_policies,
                ),
                ("x-xss-protection", &options.x_xss_protection),
            ];
            for (name, value) in headers {
                if let Some(value) = value {
                    set_response_header(&mut response, name, value);
                }
            }
            Ok(response)
        }
    })
}

// ---------------------------------------------------------------------
// Auth
// ---------------------------------------------------------------------

fn unauthorized(challenge: &str) -> Response {
    Response::new(401, b"Unauthorized".to_vec())
        .header("content-type", "text/plain; charset=UTF-8")
        .header("www-authenticate", challenge)
}

/// Minimal standard-alphabet base64 decoder (no new dependency).
fn base64_decode(input: &str) -> Option<Vec<u8>> {
    fn value(byte: u8) -> Option<u32> {
        match byte {
            b'A'..=b'Z' => Some(u32::from(byte - b'A')),
            b'a'..=b'z' => Some(u32::from(byte - b'a') + 26),
            b'0'..=b'9' => Some(u32::from(byte - b'0') + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes: Vec<u8> = input
        .bytes()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        if chunk.len() < 2 {
            return None;
        }
        let mut acc: u32 = 0;
        let mut padding = 0;
        for (index, byte) in chunk.iter().enumerate() {
            acc <<= 6;
            if *byte == b'=' {
                padding += 1;
            } else {
                if padding > 0 {
                    return None;
                }
                acc |= value(*byte)?;
            }
            let _ = index;
        }
        acc <<= 6 * (4 - chunk.len());
        out.push((acc >> 16) as u8);
        if chunk.len() > 2 && padding < 2 {
            out.push((acc >> 8) as u8);
        }
        if chunk.len() > 3 && padding < 1 {
            out.push(acc as u8);
        }
    }
    Some(out)
}

/// HTTP Basic auth with a verifier closure `(username, password)`.
pub fn basic_auth_with<E: Send + Sync + 'static>(
    realm: impl Into<String>,
    verify: impl Fn(&str, &str) -> bool + Send + Sync + 'static,
) -> Middleware<E> {
    let realm = realm.into();
    let verify = Arc::new(verify);
    wrap(move |ctx: Context<E>, inner: HandlerFn<E>| {
        let realm = realm.clone();
        let verify = verify.clone();
        async move {
            let challenge = format!("Basic realm=\"{realm}\"");
            let credentials = ctx
                .req
                .header("authorization")
                .and_then(|header| header.strip_prefix("Basic "))
                .and_then(base64_decode)
                .and_then(|decoded| String::from_utf8(decoded).ok())
                .and_then(|text| {
                    text.split_once(':')
                        .map(|(user, pass)| (user.to_owned(), pass.to_owned()))
                });
            match credentials {
                Some((user, pass)) if verify(&user, &pass) => call_inner(&inner, ctx).await,
                _ => Ok(unauthorized(&challenge)),
            }
        }
    })
}

/// Constant-time equality for credential checks: XOR accumulation
/// over the longer input, no early exit on mismatch. Length itself
/// is not hidden (documented, acceptable for this layer).
fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut diff = (a.len() ^ b.len()) as u32;
    for index in 0..a.len().max(b.len()) {
        let x = a.get(index).copied().unwrap_or(0);
        let y = b.get(index).copied().unwrap_or(0);
        diff |= u32::from(x ^ y);
    }
    diff == 0
}

/// HTTP Basic auth for one username/password pair. Comparison is
/// constant-time; a custom verifier closure
/// ([`basic_auth_with`]) is responsible for its own.
pub fn basic_auth<E: Send + Sync + 'static>(
    username: impl Into<String>,
    password: impl Into<String>,
) -> Middleware<E> {
    let username = username.into();
    let password = password.into();
    basic_auth_with("Restricted", move |user, pass| {
        // Evaluate both comparisons before combining.
        let user_ok = constant_time_eq(user, &username);
        let pass_ok = constant_time_eq(pass, &password);
        user_ok && pass_ok
    })
}

/// Bearer token auth with a verifier closure.
pub fn bearer_auth_with<E: Send + Sync + 'static>(
    verify: impl Fn(&str) -> bool + Send + Sync + 'static,
) -> Middleware<E> {
    let verify = Arc::new(verify);
    wrap(move |ctx: Context<E>, inner: HandlerFn<E>| {
        let verify = verify.clone();
        async move {
            let token = ctx
                .req
                .header("authorization")
                .and_then(|header| header.strip_prefix("Bearer "));
            match token {
                Some(token) if verify(token) => call_inner(&inner, ctx).await,
                _ => Ok(unauthorized("Bearer")),
            }
        }
    })
}

/// Bearer token auth for one token. Comparison is constant-time; a
/// custom verifier closure ([`bearer_auth_with`]) is responsible
/// for its own.
pub fn bearer_auth<E: Send + Sync + 'static>(token: impl Into<String>) -> Middleware<E> {
    let token = token.into();
    bearer_auth_with(move |candidate| constant_time_eq(candidate, &token))
}

// ---------------------------------------------------------------------
// Body limit
// ---------------------------------------------------------------------

/// Reject requests whose body exceeds `limit` bytes with 413.
/// Adapters already cap buffered bodies (16 MiB); this is the
/// per-route/application limit, Hono `bodyLimit` parity. Checks the
/// declared `Content-Length` first, then the buffered body.
/// Reject a request body larger than the limit with a 413.
///
/// The limit is enforced against the declared content-length and
/// against a buffered body. A streamed, undeclared body is counted
/// explicitly by this middleware: at most `limit + 1` bytes are read
/// ahead and replayed to downstream, so enforcement never buffers
/// more than the limit.
pub fn body_limit<E: Send + Sync + 'static>(limit: usize) -> Middleware<E> {
    wrap(move |mut ctx: Context<E>, inner: HandlerFn<E>| async move {
        let declared = ctx
            .req
            .header("content-length")
            .and_then(|value| value.parse::<usize>().ok());
        let buffered = ctx.req.body.len();
        if declared.is_some_and(|length| length > limit)
            || buffered.is_some_and(|length| length > limit)
        {
            return Ok(Response::new(413, b"Payload Too Large".to_vec())
                .header("content-type", "text/plain; charset=UTF-8"));
        }
        // Streamed, undeclared: this middleware explicitly opts into
        // counting. Read at most limit+1 bytes; replay what was read
        // ahead of the remaining stream so downstream sees the body
        // intact and unbuffered beyond the limit.
        if declared.is_none()
            && let crate::body::Body::Stream(stream) = &ctx.req.body
            && let Some(mut source) = stream.take()
        {
            use futures_util::StreamExt;
            let mut head: Vec<u8> = Vec::new();
            let mut exhausted = false;
            while head.len() <= limit {
                match source.next().await {
                    Some(Ok(chunk)) => head.extend_from_slice(&chunk),
                    Some(Err(error)) => return Err(crate::net::Error::new(error.message())),
                    None => {
                        exhausted = true;
                        break;
                    }
                }
            }
            if head.len() > limit {
                return Ok(Response::new(413, b"Payload Too Large".to_vec())
                    .header("content-type", "text/plain; charset=UTF-8"));
            }
            ctx.req.body = if exhausted {
                crate::body::Body::from(head)
            } else {
                let replay = futures_util::stream::once(async move {
                    Ok::<bytes::Bytes, crate::body::StreamError>(bytes::Bytes::from(head))
                })
                .chain(source);
                crate::body::Body::stream(Box::pin(replay))
            };
        }
        call_inner(&inner, ctx).await
    })
}

// ---------------------------------------------------------------------
// Request ID
// ---------------------------------------------------------------------

/// The request id assigned by [`request_id`], stored as a typed
/// context variable: `c.get::<RequestId>()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestId(pub String);

/// Echo the incoming `x-request-id` header, or generate `req-<n>`
/// from a per-middleware counter (platform-free: no randomness, no
/// clock). The id is set on the response and as a [`RequestId`]
/// context variable. Use [`request_id_with`] for UUIDs etc. — the
/// generator is the adapter's/downstream's choice.
pub fn request_id<E: Send + Sync + 'static>() -> Middleware<E> {
    let counter = Arc::new(AtomicU64::new(0));
    request_id_with("x-request-id", move || {
        format!("req-{}", counter.fetch_add(1, Ordering::SeqCst) + 1)
    })
}

pub fn request_id_with<E: Send + Sync + 'static>(
    header: impl Into<String>,
    generate: impl Fn() -> String + Send + Sync + 'static,
) -> Middleware<E> {
    let header = header.into();
    let generate = Arc::new(generate);
    wrap(move |ctx: Context<E>, inner: HandlerFn<E>| {
        let header = header.clone();
        let generate = generate.clone();
        async move {
            let id = ctx
                .req
                .header(&header)
                .map(str::to_owned)
                .unwrap_or_else(|| generate());
            ctx.set(RequestId(id.clone()));
            let mut response = call_inner(&inner, ctx).await?;
            set_response_header(&mut response, &header, &id);
            Ok(response)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::Request;

    fn request(method: &str, path: &str, headers: &[(&str, &str)]) -> Request {
        let mut request = Request::new(method, &format!("http://localhost{path}"));
        request.headers = headers
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        request
    }

    fn header<'a>(response: &'a Response, name: &str) -> Option<&'a str> {
        response
            .headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn layered(middleware: Middleware<()>) -> Stack {
        let app = Stack::new();
        app.layer("/*", middleware);
        routes(&app);
        app
    }

    fn text_app() -> Stack {
        let app = Stack::new();
        routes(&app);
        app
    }

    fn routes(app: &Stack) {
        app.get("/hello", |c: Context<()>, _next: Next<()>| async move {
            Ok(c.text("hello", 200))
        });
        app.post("/hello", |c: Context<()>, _next: Next<()>| async move {
            Ok(c.text("posted", 201))
        });
    }

    async fn dispatch(app: &Stack, request: Request) -> Response {
        app.dispatch(request, Arc::new(())).await
    }

    /// Middleware that records entry/exit into a shared log.
    fn tracer(name: &'static str, log: Arc<Mutex<Vec<String>>>) -> Middleware<()> {
        wrap(move |ctx: Context<()>, inner: HandlerFn<()>| {
            let log = log.clone();
            async move {
                log.lock_recover().push(format!("{name} in"));
                let response = call_inner(&inner, ctx).await?;
                log.lock_recover().push(format!("{name} out"));
                Ok(response)
            }
        })
    }

    #[tokio::test]
    async fn endo_identity_and_compose_order() {
        // Identity is a unit on both sides.
        let log = Arc::new(Mutex::new(Vec::new()));
        let app = layered(Middleware::identity().then(tracer("a", log.clone())));
        let response = dispatch(&app, request("GET", "/hello", &[])).await;
        assert_eq!(response.status, 200);
        assert_eq!(*log.lock_recover(), ["a in", "a out"]);

        // compose: a.compose(b) == a ∘ b, a outermost.
        // then: a.then(b) == a outermost, then b. Same stack.
        for stack in [
            tracer("a", log.clone()).compose(tracer("b", log.clone())),
            tracer("a", log.clone()).then(tracer("b", log.clone())),
        ] {
            log.lock_recover().clear();
            let app = layered(stack);
            dispatch(&app, request("GET", "/hello", &[])).await;
            assert_eq!(
                *log.lock_recover(),
                ["a in", "b in", "b out", "a out"],
                "first in stack listing is outermost"
            );
        }

        // Associativity: (a∘b)∘c == a∘(b∘c) observationally.
        let mut logs = Vec::new();
        for stack in [
            tracer("a", log.clone())
                .compose(tracer("b", log.clone()))
                .compose(tracer("c", log.clone())),
            tracer("a", log.clone())
                .compose(tracer("b", log.clone()).compose(tracer("c", log.clone()))),
        ] {
            log.lock_recover().clear();
            let app = layered(stack);
            dispatch(&app, request("GET", "/hello", &[])).await;
            logs.push(log.lock_recover().clone());
        }
        assert_eq!(logs[0], logs[1]);
        assert_eq!(logs[0], ["a in", "b in", "c in", "c out", "b out", "a out"]);
    }

    #[tokio::test]
    async fn layer_registration_order_is_outermost_first() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let app = Stack::new();
        app.layer("/*", tracer("first", log.clone()));
        app.use_("/*", tracer("second", log.clone())); // use_ accepts Middleware too
        routes(&app);
        dispatch(&app, request("GET", "/hello", &[])).await;
        assert_eq!(
            *log.lock_recover(),
            ["first in", "second in", "second out", "first out"]
        );
    }

    #[tokio::test]
    async fn cors_preflight_and_actual() {
        let app = layered(cors(CorsOptions {
            origin: Some(vec!["https://example.com".to_owned()]),
            allow_credentials: true,
            max_age: Some(600),
            ..Default::default()
        }));
        let preflight = dispatch(
            &app,
            request(
                "OPTIONS",
                "/hello",
                &[
                    ("origin", "https://example.com"),
                    ("access-control-request-method", "POST"),
                    ("access-control-request-headers", "x-custom"),
                ],
            ),
        )
        .await;
        assert_eq!(preflight.status, 204);
        assert_eq!(
            header(&preflight, "access-control-allow-origin"),
            Some("https://example.com")
        );
        assert!(
            header(&preflight, "access-control-allow-methods")
                .unwrap()
                .contains("POST")
        );
        assert_eq!(
            header(&preflight, "access-control-allow-headers"),
            Some("x-custom")
        );
        assert_eq!(
            header(&preflight, "access-control-allow-credentials"),
            Some("true")
        );
        assert_eq!(header(&preflight, "access-control-max-age"), Some("600"));

        let actual = dispatch(
            &app,
            request("GET", "/hello", &[("origin", "https://example.com")]),
        )
        .await;
        assert_eq!(actual.status, 200);
        assert_eq!(
            header(&actual, "access-control-allow-origin"),
            Some("https://example.com")
        );

        let denied = dispatch(
            &app,
            request("GET", "/hello", &[("origin", "https://evil.example")]),
        )
        .await;
        assert_eq!(header(&denied, "access-control-allow-origin"), None);
    }

    #[tokio::test]
    async fn cors_credentials_wildcard_or_missing_origin_rejected_at_construction() {
        for origin in [
            Some(vec!["*".to_owned()]),
            Some(vec!["https://example.com".to_owned(), "*".to_owned()]),
            Some(Vec::new()),
            None,
        ] {
            assert!(
                try_cors::<()>(CorsOptions {
                    origin,
                    allow_credentials: true,
                    ..Default::default()
                })
                .is_err()
            );
        }
        // Wildcard without credentials still emits "*".
        let app = layered(cors(CorsOptions::default()));
        let actual = dispatch(
            &app,
            request("GET", "/hello", &[("origin", "https://example.com")]),
        )
        .await;
        assert_eq!(header(&actual, "access-control-allow-origin"), Some("*"));
        assert_eq!(header(&actual, "access-control-allow-credentials"), None);
    }

    #[tokio::test]
    async fn body_limit_413() {
        let app = layered(body_limit(4));
        let mut big = request("POST", "/hello", &[]);
        big.body = b"12345".to_vec().into();
        assert_eq!(dispatch(&app, big).await.status, 413);
        let mut small = request("POST", "/hello", &[]);
        small.body = b"1234".to_vec().into();
        assert_eq!(dispatch(&app, small).await.status, 201);
        let declared = request("POST", "/hello", &[("content-length", "99")]);
        assert_eq!(dispatch(&app, declared).await.status, 413);
    }

    #[tokio::test]
    async fn etag_304() {
        let app = layered(etag(EtagOptions::default()));
        let first = dispatch(&app, request("GET", "/hello", &[])).await;
        let tag = header(&first, "etag").expect("etag set").to_owned();
        assert!(tag.starts_with("W/\""));
        let second = dispatch(&app, request("GET", "/hello", &[("if-none-match", &tag)])).await;
        assert_eq!(second.status, 304);
        assert!(second.body.is_empty());
        assert_eq!(header(&second, "etag"), Some(tag.as_str()));
        let stale = dispatch(
            &app,
            request("GET", "/hello", &[("if-none-match", "\"nope\"")]),
        )
        .await;
        assert_eq!(stale.status, 200);
        // Weak comparison: strong form of the tag also matches.
        let strong_form = tag.trim_start_matches("W/").to_owned();
        let weak_compared = dispatch(
            &app,
            request("GET", "/hello", &[("if-none-match", &strong_form)]),
        )
        .await;
        assert_eq!(weak_compared.status, 304);
        // Range requests skip etag entirely.
        let ranged = dispatch(&app, request("GET", "/hello", &[("range", "bytes=0-1")])).await;
        assert_eq!(header(&ranged, "etag"), None);
        // HEAD keeps the validator, body cleared by dispatch.
        let head = dispatch(&app, request("HEAD", "/hello", &[])).await;
        assert_eq!(header(&head, "etag"), Some(tag.as_str()));
        assert!(head.body.is_empty());
    }

    #[tokio::test]
    async fn auth_basic_and_bearer() {
        let app = layered(basic_auth("ada", "secret"));
        // ada:secret
        let ok = dispatch(
            &app,
            request(
                "GET",
                "/hello",
                &[("authorization", "Basic YWRhOnNlY3JldA==")],
            ),
        )
        .await;
        assert_eq!(ok.status, 200);
        let denied = dispatch(&app, request("GET", "/hello", &[])).await;
        assert_eq!(denied.status, 401);
        assert!(
            header(&denied, "www-authenticate")
                .unwrap()
                .starts_with("Basic realm=")
        );

        let app = layered(bearer_auth("token-123"));
        let ok = dispatch(
            &app,
            request("GET", "/hello", &[("authorization", "Bearer token-123")]),
        )
        .await;
        assert_eq!(ok.status, 200);
        let denied = dispatch(
            &app,
            request("GET", "/hello", &[("authorization", "Bearer wrong")]),
        )
        .await;
        assert_eq!(denied.status, 401);
        assert_eq!(header(&denied, "www-authenticate"), Some("Bearer"));
    }

    #[tokio::test]
    async fn secure_headers_present() {
        let app = layered(secure_headers(SecureHeadersOptions::default()));
        let response = dispatch(&app, request("GET", "/hello", &[])).await;
        assert_eq!(header(&response, "x-content-type-options"), Some("nosniff"));
        assert_eq!(header(&response, "x-frame-options"), Some("SAMEORIGIN"));
        assert_eq!(header(&response, "referrer-policy"), Some("no-referrer"));
        assert!(
            header(&response, "strict-transport-security")
                .unwrap()
                .contains("max-age=15552000")
        );
    }

    #[tokio::test]
    async fn request_id_echo_and_generate() {
        let app = layered(request_id());
        let echoed = dispatch(
            &app,
            request("GET", "/hello", &[("x-request-id", "abc-123")]),
        )
        .await;
        assert_eq!(header(&echoed, "x-request-id"), Some("abc-123"));
        let generated = dispatch(&app, request("GET", "/hello", &[])).await;
        assert_eq!(header(&generated, "x-request-id"), Some("req-1"));
        let next = dispatch(&app, request("GET", "/hello", &[])).await;
        assert_eq!(header(&next, "x-request-id"), Some("req-2"));
    }

    #[tokio::test]
    async fn logger_callback_invoked() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink_lines = lines.clone();
        let app = layered(logger(move |line| sink_lines.lock_recover().push(line)));
        dispatch(&app, request("GET", "/hello", &[])).await;
        assert_eq!(
            *lines.lock_recover(),
            ["<-- GET /hello", "--> GET /hello 200"]
        );
    }

    #[test]
    fn base64_decode_roundtrip_cases() {
        assert_eq!(base64_decode("YWRhOnNlY3JldA==").unwrap(), b"ada:secret");
        assert_eq!(base64_decode("YQ==").unwrap(), b"a");
        assert_eq!(base64_decode("YWI=").unwrap(), b"ab");
        assert_eq!(base64_decode("YWJj").unwrap(), b"abc");
        assert!(base64_decode("!!!").is_none());
    }
}
