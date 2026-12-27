# Adversarial review opinion — LazyFile / BlobSource reference functions

**Verdict: COMMENT / not an approval for production adoption.**

## Scope reviewed

Reviewed the pure TypeScript `parseSourceUri` and `resolveSliceSteps` references, the pure Rust `parse_source_uri` and `resolve_slice_steps` references, their test vectors, and the existing `src/fs/file.rs` implementation for integration risk.

## Positive findings

- Raw path components are checked before WHATWG URL parsing can normalize dot segments.
- Unsupported schemes fail closed; `file:` requires an empty authority; HTTPS credentials are rejected.
- Malformed percent escapes and encoded NUL are rejected. Encoded slash/backslash is rejected before one-time component decoding.
- Git fragment metadata requires exactly one non-empty relative `path`, permits at most one `ref`, and rejects duplicate/unknown keys.
- Range composition uses half-open ranges, clamps offsets like `Blob.slice()`, composes nested views, handles negative offsets and empty files, and avoids integer wraparound.
- Reversed ranges produce an empty range at the normalized start, rather than swapping endpoints.

## Confirmed defects found and corrected in this branch

- TypeScript parsed Git refs without applying its existing Git-ref validator. It therefore accepted values such as `bad..ref` that Rust rejected. The TypeScript parser now applies the validator.
- The Rust module contained a second, duplicate parser implementation appended after its test module. This created duplicate function definitions and prevented compilation. The duplicate block was removed.
- Rust accepted empty path components in the repository URL (for example, a doubled slash before the owner). Repository path validation now rejects empty components.
- The TypeScript authority checks were looser than Rust's. They now reject empty/zero/out-of-range ports, trailing-dot hosts, non-ASCII host labels, credentials, and malformed IPv6 authority syntax to match the conservative Rust parser.
- Rust accepted invalid all-numeric IPv4 authorities such as `999.999.999.999`, while the TypeScript WHATWG URL parse rejected them. Rust now validates numeric/dotted authorities with `Ipv4Addr`, and both test suites include the rejection vector.

The tests now include the corresponding Git-ref, duplicate-slash, port-zero, trailing-dot, and IDN-host rejection vectors. These are source-level corrections; they have not been executed in this environment.

## Adversarial cases represented

Canonical `file:`, `https:`, and `git+https:`; unsupported schemes; remote file authorities; embedded credentials; malformed escapes in path and query; encoded separators; encoded dot traversal; NUL; duplicate/unknown Git fragment keys; absent Git path; invalid host/port forms; nested slices; negative offsets; reversed and empty ranges; out-of-bounds clamping; invalid/non-finite and unsafe TypeScript offsets.

## Blocking integration caveat

The new parser is a reference module and is not wired into the existing N-API `File` class. The current `src/fs/file.rs` accepts arbitrary filesystem paths, performs reads/writes/deletes directly, and has no injected rooted capability boundary. Its `size()` getter also maps metadata errors to `0`, conflating failure with an empty file. The new parser does not make that existing API safe and must not be described as doing so.

## Remaining limitations

- No local `npm test`, TypeScript typecheck, `cargo test`, Clippy, or WASM build was run in this review environment. No GitHub Actions run was available for the pushed commit at review time.
- The Rust URI parser is deliberately dependency-free and more conservative than WHATWG URL parsing; IDNA and full URL canonicalization parity are not claimed. TypeScript accepts a `URL` object for ergonomics, but a URL object has already undergone WHATWG normalization: callers needing rejection of the original raw spelling (including dot segments) must pass the original string. Capability-root containment remains mandatory either way.
- The tests are deterministic edge vectors, not fuzz/property tests. Add differential fuzzing across the TS and Rust implementations before relying on parser parity.
- No filesystem, HTTPS, Git transport, redirect policy, validator pinning, cancellation, stream backpressure, or `Io.close()` implementation is included.

## Review boundary

The supplied review brief also names ActiveSlot/reload, routing compilation, PatchField transactions, lifecycle/drain, cancellation/backpressure, static Response, env precedence, and conformance gates. I did not independently verify those clauses against `spec-v2-draft.md`: that spec file and `CONTEXT.md` were not available at the requested repository paths in this session. The known-gap list in the brief is treated as reported evidence, not as independently reproduced findings. This is therefore an adversarial review of the LazyFile reference functions and their immediate integration boundary, not a complete spec-v2 conformance review.

## Additional adversarial findings from the supplied v2 brief

These findings are based on source inspection at the requested verified commit 65f61587afc82b80fab5e5b59778bae442f52f825561abf8a9c42cc3cdd57673, not on the unavailable spec text. They are separate from the pure URI/range implementation.

| Severity | Finding and evidence | Why it matters | Smallest fix |
|---|---|---|---|
| High | Generation auxiliary state is outside the generation. src/server.rs:1136-1146 updates not_found_js and timeout before publishing the new slot generation. src/server.rs:2444-2465 loads a generation lease, then separately reads those mutable fields. | A request can lease the old stack but observe the new not-found handler or timeout, violating generation isolation. | Move the not-found callback and timeout into Generation; dispatch reads all request behavior from its one lease. |
| High | Native bind/reload has a lifecycle TOCTOU. src/active_slot.rs:370-391 snapshots lifecycle, compiles/publishes, then writes listener config. src/native.rs:193-207 snapshots listener config before separately setting Binding. | Concurrent start and reload can bind using stale host/port while publishing a generation/config built from the other address snapshot. | Make snapshot+transition atomic and use a lifecycle revision/reservation; revalidate before generation publication, or serialize bind/reload through a shared transition gate. |
| High | c.signal is deadline-only and its timer is not cleaned up. src/server.rs:1597-1625 schedules a JS setTimeout for the deadline, stores the controller, but stores no timer handle and has no clearTimeout path. | The signal does not observe client disconnect; a completed request leaves a timer that can later abort its stale controller and retain closures/JS references until firing. | Tie abort to request/response cancellation as well as deadline; store timer handle per dispatch and clear it in one terminal cleanup path. |
| Medium | Unknown HEAD length is synthesized as zero. src/native.rs:366-372 emits Content-Length: 0 when neither an explicit length nor a known body length exists. | Zero asserts a known empty representation; a streamed GET may have a non-empty or unknown length. | Emit Content-Length only when the corresponding GET length is known; continue dropping/cancelling the HEAD body without polling it. |
| Medium | Failed imperative registration is recorded before it is applied. src/serve.ts:256-259 pushes to #imperative before apply; the basePath wrapper similarly pushes before calling the original method at 311-318. | If registration throws, the failed entry remains and can poison a later reload replay. | Apply to a candidate builder first, then append the imperative record only after success; ensure the candidate is discarded on any compile failure. |
| Medium | Drain policy differs by adapter. N-API src/server.rs:3116-3130 waits two seconds then aborts the task; native Rust src/native.rs:251 uses Axum graceful shutdown without a matching bound. | The same server API has different stop latency and cancellation behavior depending on adapter. | Define one documented drain deadline/default and apply it in both adapters, with an explicit forced-abort terminal state. |
| Medium | Regex compilation has no explicit input/complexity budget. src/router.rs:651-679 compiles caller-provided parameter regexes directly with no pattern-length or compiled-size cap. | The regex engine avoids catastrophic backtracking, but unbounded patterns and route counts can still impose compile-time and memory costs. | Bound route-pattern bytes, regex bytes/size, and total compiled routes per Stack; reject before mutating the route table. |
| Medium | The existing N-API File is not the proposed capability API. src/fs/file.rs accepts arbitrary path strings and performs direct read/write/delete; size() maps metadata failure to zero. | The new pure parser neither constrains this class to a granted root nor distinguishes missing/denied metadata from an empty file. | Keep the old API explicitly transitional/legacy or put it behind an injected rooted capability; make metadata failure observable rather than reporting size zero. |

### Sound areas observed

- ActiveSlot lease lifetime: src/active_slot.rs:122-167, 189-253 wraps streamed bodies with a generation lease and holds only a brief read lock to clone the generation.
- Method-aware dispatch and 405/Allow: src/net.rs:960-1061 collects path matches across methods, applies method selection, synthesizes HEAD from GET when no explicit HEAD exists, and returns 405 with Allow for path-only matches.
- Specificity ordering: src/router.rs:1030-1058 tests static > regex-param > param > optional > rest and left-to-right segment precedence.
- PatchField semantics: src/overlay.rs:303-368 implements Keep/Clear/Set and drops imperative entries for a field when that field is replaced or cleared.
- HEAD body cancellation: src/net.rs:1048-1060 computes a known length, replaces the body with empty, and drops an unread stream rather than polling it.
- Static Response restriction: src/serve.ts:70-82 rejects a body-bearing static Response and directs callers to a factory, avoiding one-shot body replay.

### Decisions, not defects by themselves

- Direct-Stack reload throwing is explicit in src/serve.ts:488-493. Keep it as a documented provisional restriction or add a separately specified reset/replacement operation; do not silently invent an overlay base.
- Port 0 is treated as “keep the already-bound ephemeral port” during reload in src/active_slot.rs:311-353; this is coherent and should be stated as a settled semantic.
- The net-owned LazyBlob direction is preferable to subclassing native Blob/File because remote metadata is asynchronous. The cost is a distinct API and explicit conversion at Web API boundaries.
- A bounded, Io-owned source cache is reversible internally; URI grammar and public Blob/File semantics are much harder to change after release.

### Execution record

I read the requested baseline source files and the proposal branch files through GitHub. I did not run cargo test, cargo check, cargo fmt, TypeScript type-checking, Vite Plus tests, or CI. The user-provided 54/54 Rust and 119/119 TypeScript baseline counts are recorded as supplied evidence, not as commands run in this review. I found no workflow run for the current PR head when checked.

The A/B/C conformance gates cannot be judged against their exact wording because spec-v2-draft.md is absent from both the repository root at the requested baseline and the proposal branch. The supplied brief's known-gap list is not treated as independently reproduced evidence.

## Opinion

The pure functions are a useful, bounded first increment and their intended invariants are explicit. I would keep this PR in draft and request executable CI plus differential fuzzing before merging. I would not approve production LazyFile behavior until the existing File surface is either explicitly out of scope or moved behind an injected, rooted capability and the new parser is actually used at the construction boundary.