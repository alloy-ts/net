# Server lifecycle, routing, reload, and source conformance draft

**Status:** review-ready draft; not an implementation certification. This file is the normative text for the decisions and fixtures listed below. It supersedes informal or contradictory wording on these topics until incorporated into the public API specification.

## 1. Scope and terminology

A *direct-Stack server* is constructed from a caller-supplied Stack and has no independently reconstructible route-registration overlay. A *managed server* owns a route-registration model from which a replacement Stack can be built. A *patch* is a partial reload update. A field operation is one of Keep, Set(value), or Clear; Keep is an operation, never a value that can be detected by checking whether a property is present.

## 2. Ratified defaults

Unless explicitly overridden: listen host is `127.0.0.1`; default request timeout is disabled; generic unhandled failures produce a non-leaking generic 500 response; the graceful-drain deadline is 30 seconds. The 30-second deadline is enforced at both the Rust transport layer and the N-API/JS dispatch layer. Whichever layer reaches the deadline first initiates cancellation; both layers converge on one final terminal outcome and idempotent cleanup.

## 3. Lifecycle, start, stop, and reload

### 3.1 State transitions

The lifecycle states are Idle, Binding, Listening, Stopping, and Closed. A successful `listen()` owns the bind operation and returns/adopts the resulting listener. A `start()` call made while Idle may initiate Binding and its callers share that one start operation. A second `start()` while that start operation is pending rejects with AlreadyStarting; it does not silently join. Once Listening, `start()` resolves immediately with the already-listening server. If `listen()` has initiated Binding, a concurrent `start()` rejects with AlreadyStarting; only `listen()` adopts that bind. This removes the ambiguous “adopt and block” case.

| Current state | `start()` | `listen()` | `stop()` |
|---|---|---|---|
| Idle | Initiate Binding | Initiate Binding; caller owns bind result | Resolve as no-op |
| Binding from start | Reject AlreadyStarting | Reject AlreadyStarting | Cancel bind and await its settlement |
| Binding from listen | Reject AlreadyStarting | Reject AlreadyListening | Cancel bind and await its settlement |
| Listening | Resolve immediately | Resolve/adopt existing listener | Enter Stopping and drain |
| Stopping | Reject Stopping | Reject Stopping | Join the one stop operation, except from a request handler |
| Closed | Reject Closed | Reject Closed | Resolve idempotently |

### 3.2 No self-deadlock from request handlers

A request handler is not permitted to await an operation whose completion requires that same request lease to be released. Therefore `reload()` and `stop()` called from an active request-handler context reject immediately with `LIFECYCLE_REENTRANT`; they do not wait for Idle or drain. This applies even if the server is already Stopping. The check is based on request context, not merely the current lifecycle state. External callers may await drain normally.

### 3.3 Drain and timeout

Stopping rejects new dispatches, signals active requests to cancel when the deadline expires, and waits only until the shared 30-second deadline. The Rust listener and N-API dispatch layer each enforce a bounded deadline so a stalled JS callback cannot keep the native listener alive indefinitely. Cleanup is idempotent. The deadline produces a final timeout outcome only if no earlier final outcome has been committed.

## 4. Routing and path normalization

### 4.1 One normalization algorithm

Before route matching, normalize both the registered pattern and incoming request path using the same algorithm and the same segment rules: parse the path, validate percent escapes, decode each segment exactly once as UTF-8, reject encoded path separators and NUL, resolve dot segments (`.` removed; `..` removes one preceding segment and is rejected if it would escape root), collapse repeated separators, and then compare normalized segments. A malformed or ambiguous path is rejected before route selection. Query strings are not part of route matching. A request received through Fetch and a request received on the wire must converge to the same normalized path; adapters must preserve the original raw path long enough to apply this algorithm and must not rely on URL-parser normalization alone.

Consequently `/%61dmin` normalizes to `/admin` and can never fall through to a parameter route while skipping guards attached to the static route.

### 4.2 Deterministic precedence

For a request method and normalized path, candidates are ranked by this lexicographic specificity tuple: (1) exact static segment count descending; (2) constrained parameter segment count descending; (3) required parameter segment count descending; (4) optional parameter segment count ascending; (5) wildcard/catch-all segment count ascending; (6) explicit method before `all()`; (7) registration order ascending (first registered wins). A route is selected once using this ordering; middleware/guards attached to that route execute only after selection. No fallback to a less-specific route occurs because a selected handler declines.

HEAD resolution first considers explicit HEAD candidates using the same precedence. If none match, GET candidates are considered and the selected GET response body is suppressed. Thus with `GET /users` and `HEAD /:id`, `HEAD /users` selects the explicit HEAD parameter route; with only GET /users, HEAD /users uses GET fallback.

Optional segments are compared segment-wise. A route with a required static segment outranks an optional parameter at the same position; when the optional segment is absent, the shorter matching candidate participates using the same tuple. `all()` is a method fallback and always ranks below an explicit method on the same normalized pattern, regardless of registration order.

### 4.3 Registration tie and mount semantics

When two candidates have equal specificity and method class, the first registered route wins. This rule applies across direct routes and mounted routes after flattening their effective path. Mount insertion order is preserved.

## 5. Environment snapshots

A generation snapshot copies and freezes the top-level environment record at publication time. It does not recursively clone or freeze values. Environment bindings—including handles, functions, class instances, sockets, and other mutable objects—are shared by reference across generations. Mutating a referenced binding is therefore visible to all generations that hold that reference; callers who require isolation must replace the binding with a new value when publishing a generation. The snapshot guarantees only top-level key/value association stability, not deep immutability or resource duplication.

## 6. Reload and Stack replacement

### 6.1 Direct-Stack safety

Any non-empty reload patch against a direct-Stack server throws `DIRECT_STACK_RELOAD_UNSUPPORTED` before publishing or mutating anything. This includes patches containing only Set, only Clear, or any mixture. An empty patch is a true no-op and resolves without changing the server. Keep is represented by an explicit operation, not by `undefined`; `undefined` is never overloaded as Keep. `replaceStack(newStack)` is the only supported way to change a direct-Stack server's route graph.

### 6.2 Managed-server patch operations

For managed servers, Keep leaves a field unchanged; Set replaces it; Clear removes it or restores the documented absence/default for that field. Keep is the default for omitted fields. A property whose value is `undefined` is invalid unless the field schema explicitly allows undefined. Empty patch means no fields were supplied and is a no-op.

### 6.3 Route field replacement

Setting routes replaces the complete managed route-registration set. It removes prior `route()` registrations, `basePath()` entries and mounted/supplied Stack routes from that set; it does not merge them implicitly. The caller must include all desired routes in the replacement value. Clearing routes removes all managed routes. The `fetch` fallback slot and `notFound` handler are independent fields: Set/Clear on `fetch` affects only `fetch`; it never implicitly changes `notFound`. Set/Clear on `notFound` affects only that handler. If a replacement API accepts an entire Stack, its routes are authoritative and the managed registration overlay is not appended unless the API explicitly documents a separate composition operation.

## 7. Lazy source and Blob interoperability

A lazy source whose size is unknown cannot implement the platform `Blob` contract: `Blob.size` is synchronous and numeric. Keep unknown-size sources as a distinct `Source` / `BlobSource` abstraction with asynchronous `stat()`, `stream()`, and range operations. Provide an explicit asynchronous conversion such as `toBlob(): Promise<Blob>`; it resolves metadata and materializes bytes under configured size limits before constructing a native Blob. Do not expose an unknown or undefined size as a conforming Blob.

For Git-backed sources, resolve a branch, tag, or ref once and pin the immutable commit ID. Cache keys and source identity use the resolved commit ID plus repository and path, never the mutable ref name. Metadata and reads for one source instance must use that same commit.

## 8. Terminal outcome arbitration

The arbiter commits the final response outcome, not the first exception observed. An ApplicationError may enter the error handler without committing a terminal response. The deadline remains active while the error handler runs. If the deadline expires before the error handler produces a final response, the arbiter commits the timeout response (504); later error-handler completion is ignored and cleanup runs once. If the handler commits a final response first, a later deadline is ignored. The same final-outcome rule applies to cancellation and disconnect, with the documented precedence: a response already committed wins; otherwise the first terminal event to commit wins. All losing events are idempotently ignored.

## 9. Security and soundness gates

These are blocking gates, not informational follow-ups:

- **SEC-CORS-01:** credentialed CORS responses must never reflect an unvalidated arbitrary Origin. Validate against the configured allow-list (or an explicitly configured origin predicate), emit `Access-Control-Allow-Credentials: true` only for an allowed origin, and emit `Vary: Origin` when the response varies by Origin. Test disallowed, absent, opaque/null, and allowed origins, including preflight.
- **UNSOUND-STATIC-01:** audit every `to_static` transmute and every path that relies on it. Replace with scoped borrows or rooted handles whose lifetime is proven to remain within the owning live N-API environment and callback scope. Each remaining transmute requires a written safety proof and a targeted test; unresolved transmute means Gate A fails. No broad claim of soundness is permitted from happy-path tests alone.

## 10. Ratification gates and pinned fixture contract

The gate definitions and fixture IDs below are the complete minimum acceptance contract for this draft. A test not implemented is `UNSUPPORTED`, never an implicit pass. Gate status is reported against the exact commit containing this file and the fixture suite; a branch name alone is not a pin.

| Gate | Required outcome |
|---|---|
| A — FFI ownership | Rooting, environment/thread affinity, callback scope, byte-window copy, teardown, and transmute audit pass; no stale-env calls, aliasing, or unsound lifetime widening |
| B — lifecycle/routing | Snapshot consistency, deterministic route precedence, direct-Stack patch rejection, no handler self-deadlock, one final outcome, and lease retirement pass |
| C — streams/transport | Demand/backpressure bounds, HEAD no-pull, disconnect cancellation, deadline races, and cleanup pass |

### Required deterministic fixtures

| ID | Gate | Fixture | Required assertion |
|---|---|---|---|
| A-01 | A | Root survives GC | Rooted JS value remains reachable until final unref |
| A-02 | A | Final unroot | No stale strong handle or premature unroot |
| A-03 | A | Off-thread drop | N-API release is queued to owner thread exactly once |
| A-04 | A | Environment shutdown | No N-API call after environment teardown |
| A-05 | A | Wrong environment/thread | Deterministic rejection before dereference |
| A-06 | A | Typed-array window | Copy exactly byteOffset..byteOffset+byteLength |
| A-07 | A | Promise rejection ownership | Joined rejection reaches caller; detached rejection reaches sink once |
| A-08 | A | Callback/finalizer reentrancy | No lock/RefCell deadlock or double release |
| B-01 | B | Direct Stack partial patch | Every non-empty patch throws; original routes remain intact |
| B-02 | B | Empty patch and Keep | Empty patch is no-op; explicit Keep is valid; undefined is not Keep |
| B-03 | B | Handler calls reload/stop | Both reject promptly; request and drain settle without deadlock |
| B-04 | B | Start during listen bind | start rejects AlreadyStarting; listen owns bind |
| B-05 | B | Route precedence | HEAD, explicit method vs all, optional segments, and first-registration tie are deterministic |
| B-06 | B | Normalization equivalence | Encoded static path and dot-segment paths normalize identically before guards/route selection |
| B-07 | B | Environment snapshot | Top-level copied/frozen; nested handles shared by reference |
| B-08 | B | Route replacement | routes Set replaces route(), basePath and supplied Stack routes; fetch/notFound remain independent |
| B-09 | B | Final outcome deadline | Timeout during onError wins until final response commits; exactly one final outcome |
| C-01 | C | Demand pull | No source work without demand |
| C-02 | C | Strict byte budget | Queued plus in-flight bytes remain within declared budget/credit |
| C-03 | C | HEAD cancellation | Zero pulls and one cancellation |
| C-04 | C | Disconnect cancellation | Real socket disconnect reaches source cancellation |
| C-05 | C | Deadline vs disconnect | Exactly one final outcome and one cleanup |
| C-06 | C | Error handler deadline | Deadline remains active through onError |
| C-07 | C | Drain cap | Rust and N-API both enforce the 30-second maximum; stalled callback cannot hold listener indefinitely |

### Evidence and pinning

The complete fixture descriptions above are part of this document; executable JSON fixtures must use these exact IDs and record the commit hash of this document in their result metadata. A ratification report must name (1) the full Git commit SHA containing this draft, (2) the fixture-suite commit SHA, (3) OS/runtime versions, and (4) PASS/FAIL/UNSUPPORTED for every ID. If fixtures are stored in another commit, pin that exact commit SHA in the report. Do not refer to an unpinned appendix, branch name, or “on branch” artifact as a gate definition.

**Ratification rule:** all A, B, and C fixtures must pass on the exact candidate implementation commit; security and soundness gates SEC-CORS-01 and UNSOUND-STATIC-01 must also pass. Any FAIL or unresolved UNSUPPORTED in a required environment blocks ratification. This draft defines the contract; it does not claim that the current implementation has passed it.
