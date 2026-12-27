# Adversarial review opinion — PR #1 combined branch (review #6)

**Verdict: request changes; keep PR #1 draft and do not merge it to its base.** The combined branch contains meaningful fixes, but the review surface is substantially larger than the original ActiveSlot issue. I found a concrete lifecycle gap in cancellation of streamed responses, a transactional-integrity issue in the regexp router, and several important security/verification gates that remain unresolved.

Reviewed target: PR #1, head `d081c3388906370e2da7b117f7a02002612d4979588cd7ce178529579b43ed23` (branch `proposal/lazy-file-blob-source`), including the changes incorporated from PRs #2 and #4. This is a source review, not a test pass.

## Findings

### P1 — `c.signal` is no longer tied to the lifetime of a streamed response

**Evidence:** `src/server.rs`, `dispatch_inner` around lines 2694–2710. The `DispatchAbortGuard` is disarmed immediately after `generation_stack.dispatch(...).await` returns. That return produces the response headers/body handle; it does not mean the response body has been consumed or that the peer is still connected. The response body is then wrapped only with the generation lease (`guard_response`), not with a cancellation guard that calls `StreamRegistry::abort_once`.

**Impact:** if a handler returns a long-lived or producer-backed response stream and the client disconnects while that body is being sent, the body may be dropped by the transport, but the framework-owned `c.signal` is not aborted by this guard. Producers that use `c.signal` for cleanup can continue work after the peer is gone. PR #4 therefore covers cancellation while the dispatch future is pending, not the full request/response lifetime.

**Required:** carry a cancellation owner into the response-body stream and abort the request signal when that stream is dropped before normal completion. Disarm only on normal body completion, and preserve the distinction between normal EOF, stream error, HEAD suppression, timeout, and transport cancellation. Add adapter-level tests for disconnect before headers, disconnect during body streaming, normal completion, and timeout/disconnect races.

### P2 — `RegExpRouter::add` can leave partial state after a rejected registration

**Evidence:** `src/router.rs`, `RegExpRouter::add`. It expands an optional route into multiple patterns, then mutates `validators`, `routes`, and `index` inside a loop. `validator.insert(&pattern)?` can fail on a later expansion after earlier expansions have already been inserted and pushed. The method then returns `Err` while retaining those earlier mutations.

**Impact:** a failed registration is not atomic for direct `RegExpRouter` use. It can leave phantom matches/validator state and consume route indexes and budget despite reporting that the route was rejected. `SmartRouter` usually falls back to the trie when the regexp implementation rejects a route, which reduces exposure in that path, but it does not make the underlying router operation transactional; if every implementation rejects (for example, because of independent limits), the rejected router instances are retained.

**Required:** validate every expanded pattern against a cloned/staged validator state and compile all entries before mutating live state; publish the staged routes/index/budget only after all expansions succeed. Add a regression that deliberately causes a conflict on a later optional expansion and proves that matching, route count, validator behavior, and budget are unchanged after the error.

### P2 — the route memory budget is not a complete retained-memory bound

**Evidence:** `src/router.rs`. `RegExpRouter` accounts for compiled expression source length, but stores parameter keys separately. `TrieRouter`'s `added_pattern_bytes` accounts only for parameter expression source, not all retained static path segments, parameter names, map keys, and node/container overhead.

**Impact:** the 1 MiB counter is a useful source-expression limit, but it is not an aggregate bound on the memory retained by either router. The current naming/comments and review narrative should not imply that it bounds total router memory.

**Required:** either rename/document it precisely as an expression-source budget and add separate bounds for retained route/path/key material and trie nodes, or implement a conservative aggregate accounting scheme that includes all attacker-controlled retained strings and generated nodes. Add adversarial tests with long parameter names and many static segments.

### P2 — unrestricted filesystem authority remains in the legacy N-API `File`

**Evidence:** `src/fs/file.rs`. The constructor accepts arbitrary path strings; `bytes`, `stream`, `write`, and `delete` operate directly on those paths. The `File.size` metadata error correction from PR #2 is good, but it does not create an authority boundary. The new URI parser is pure and is not wired into this class; even URI validation would not itself grant or constrain filesystem capability.

**Impact:** code with access to this API can read, overwrite, or delete arbitrary paths available to the process. Symlink and TOCTOU behavior is not constrained by a root capability.

**Required:** provide an explicitly granted rooted capability and handle-relative, symlink-safe operations for read/write/delete, or explicitly remove/deprecate the unrestricted entry points. Do not treat canonicalizing a path string or defaulting to the current working directory as a sufficient fix.

### P2 — the LazyFile / BlobSource implementation is a proposal, not a runtime feature

**Evidence:** `docs/design/lazy-file-blob-source.md`, `src/source-uri.ts`, and `src/source_uri.rs`. The TypeScript/Rust code implements pure URI parsing and slice-range reference functions. The filesystem, HTTPS, and Git HTTPS adapters, source lifecycle/ownership, validators, range enforcement, and Io integration are not present. The existing N-API File remains separate.

**Impact:** API and security requirements in the design document must not be described as delivered runtime behavior. The pure parser tests do not establish adapter correctness, source consistency, redirect authorization, bounded buffering, or cancellation behavior.

**Required:** keep the feature explicitly marked provisional/reference-only until adapters are implemented and share a common conformance suite. Add differential fuzzing/property tests across TypeScript and Rust parsers/range resolvers before relying on them as a shared contract.

### P2 — verification and specification gates remain open

The PR body accurately records that exact-head TypeScript/Rust tests, formatting, and successful CI have not been verified. The normative A/B/C documents were not located, so conformance cannot be established. A committed test is not evidence that it passes.

**Required:** run and record the exact-head TypeScript tests/typecheck, Rust tests/check, formatting, and adapter integration tests. Obtain the normative specification documents and map each clause to code and tests. If any command cannot be run, retain that as an explicit blocker.

## Positive observations

- The ActiveSlot design keeps a generation lease through response-body completion, so reload does not prematurely discard the stack serving an in-flight stream.
- The PR #1 publication path addresses the stale Server/Stack registration problem with focused regression coverage.
- The PR #2 File.size change correctly maps only `NotFound` to zero and preserves other metadata errors.
- The PR #4 dispatch-drop guard improves cancellation when the dispatch future itself is dropped before response construction completes.
- URI parsing and range composition are separated from I/O and capability granting, which is the right boundary for pure reference code.

These positives do not close the findings above.

## Final disposition

**Request changes. Keep PR #1 draft and unmerged.** The highest-priority implementation issue is to extend cancellation ownership through streamed response completion/drop, not just until response construction. Make router registration atomic. Keep the filesystem capability boundary and exact-head test/spec gates explicit blockers. Do not claim LazyFile adapters or complete router-memory protection until those implementations exist and are verified.
