# Adversarial review opinion — LazyFile / BlobSource and the prior Server findings

**Verdict: improved, but not verified; keep PR #1 draft and unmerged until exact-head CI passes.**

## Status of the previously reported findings

| Prior finding | Current status | Evidence / qualification |
|---|---|---|
| Generation auxiliary state could diverge from the leased Stack | **Resolved in the current branch** | `JsGeneration` stores `not_found` and `timeout` in the same `Generation.config`; `dispatch_inner` loads both from the same lease. The old mutable fields remain as builder-side mirrors, not dispatch inputs. |
| Native bind/reload listener snapshot race | **Fixed in this branch; needs race tests** | `src/active_slot.rs` now holds the lifecycle lock through validation, compile/publish and address update. `src/native.rs` snapshots listener config and reserves `Binding` under that same lock. |
| `c.signal` timer cleanup and response-body cancellation | **Partially addressed in the current branch** | `src/server.rs` clears the JS deadline timer after dispatch; timeout/HEAD/response-body-drop share a terminal latch, and `CancelOnDropStream::drop` cancels the JS reader. However, request-side peer disconnect before a response body exists is not independently wired to abort `c.signal`; the raw request signal remains untouched. |
| Unknown HEAD length emitted as `Content-Length: 0` | **Fixed in this branch** | `src/native.rs` now emits Content-Length only when an explicit or computed GET length exists. |
| Failed imperative registration recorded before apply | **Already addressed in the current branch** | `src/serve.ts` applies to the builder and publishes before appending the imperative replay record. A failed apply is not appended. |
| Unsafe declarative route method keys | **Narrowly fixed in this update; needs execution** | `compileServeOptions` validates HTTP token syntax, rejects prototype method names, and dispatches known verbs through an explicit allowlist rather than indexing the Stack prototype with an untrusted key. Regression assertions were added; not run here. |
| SmartRouter emptied after a route rejected by every implementation | **Fixed in this update; regression test added** | `SmartRouter::add` now retains the existing router implementations when no router accepts a route. It only discards a rejected implementation when another router successfully accepts the registration and can take over. A regression test verifies that rejecting an oversized pattern leaves existing and later routes working. Test not executed here. |
| Adapter drain policy diverged | **Fixed to a common 2-second bound in this branch** | N-API stop already waits two seconds; native Axum now waits for graceful drain for up to two seconds after shutdown is signalled, then drops the serve future. The duration is still a hard-coded default, not configurable. |
| Route regex/pattern compilation had no explicit budget | **Partially fixed in this branch** | `src/router.rs` caps route pattern bytes at 4096, compiled regexp source at 16 KiB, and total compiled route entries at 8192 across both routers. The regex engine's own compiled-size cap remains the final per-expression memory bound; no separate aggregate byte accounting exists. |
| N-API File metadata errors looked like empty files | **Fixed narrowly; capability security remains open** | `src/fs/file.rs` preserves zero for a genuinely missing path (supported by the API) but now returns non-NotFound metadata failures instead of silently reporting zero. The existing File API still accepts arbitrary local paths and directly reads/writes/deletes them; it is not the proposed injected, rooted LazyFile capability. |
| Blocking `start()` requested while `stop()` was draining rejected instead of waiting | **Fixed in this update; regression test added** | `src/serve.ts` now checks the stopping transition before the previous blocking-start latch, then retries after stop completes. `src/serve-overlay.test.ts` covers stop/start overlap and a fresh bind. The test is committed but not executed here. |

## Remaining confirmed or material risks

1. **File API security/layering remains unresolved.** The current `File` constructor accepts arbitrary path strings and direct filesystem operations. Do not treat the pure URI parser as an access-control boundary. Before production use, retain this API as explicitly legacy or require a rooted/injected filesystem capability.
2. **Regex resource accounting is partial.** The router now caps expanded route entries at 8192, each raw pattern at 4096 bytes, and generated regexp source at 16 KiB. It does not account for aggregate compiled regexp bytes across all routes, so the aggregate memory bound is still indirect rather than explicit.
3. **Request-side cancellation remains incomplete.** The current terminal latch covers timeout, HEAD suppression, and response stream teardown. A peer disconnect while the handler is still running, before a response stream has been returned, still needs a request-body/transport cancellation path into `c.signal`.
4. **Drain is bounded but not configurable.** Two seconds is now consistent across the N-API and native adapters; choose and document whether that is the intended public default and whether it should be an option.
5. **Exact A/B/C conformance gates remain unreviewed.** `spec-v2-draft.md` and `CONTEXT.md` were not available at the requested repository paths in this session. I cannot honestly label those gates exitable or claim full spec-v2 conformance.
6. **No execution verification.** The current environment exposed GitHub file/commit operations but no repository checkout or test runner. I did not run Cargo, TypeScript, formatting, or CI commands. The changes must be built and tested on the exact PR head.

## Sound areas retained

- Generation leases wrap streamed response bodies, keeping the leased generation alive through body completion/drop.
- Dispatch reads the JS not-found handler and timeout from the same generation config as its Stack.
- Routing uses method-aware matching and path-only matches for 405/Allow; specificity tests cover static, regex-param, param, optional and wildcard precedence.
- PatchField Set/Clear semantics remove the corresponding imperative entries.
- HEAD dispatch drops unread body streams rather than polling them.
- Static body-bearing Responses are rejected in favor of a factory, avoiding one-shot response replay.

## Opinion

The specific defects previously reported for generation config isolation, bind/reload snapshotting, timer cleanup, HEAD length, registration recording, adapter drain, and the blocking start/stop restart path now have corresponding code paths and focused tests. The restart regression test has not been run. Regex input/count budgeting and File metadata reporting are partial fixes; filesystem capability isolation remains a substantive open issue. I would not merge until the new lifecycle/drain/HEAD/regex/File tests run on the exact PR head, plus the outstanding File capability decision and exact A/B/C spec review are resolved.
