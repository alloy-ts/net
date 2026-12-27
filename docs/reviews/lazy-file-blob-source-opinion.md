# Adversarial review opinion — LazyFile / BlobSource and Server reload

**Verdict: do not merge yet.** PR #1 contains useful correctness fixes and an aggregate route-pattern budget; PR #5 makes the drain timeout configurable. PR #6 adds a descriptor-rooted filesystem capability on Unix and fails closed on other platforms. Request-disconnect cancellation, unrestricted legacy File access, LazyFile adapter integration, and the requested A/B/C spec gates remain open. No build or test suite was executed against this exact head.

## Finding-by-finding disposition

| Finding | Status | Evidence / remaining qualification |
|---|---|---|
| Generation auxiliary state could diverge from the leased Stack | **Resolved in branch** | Dispatch reads not-found and timeout from the same generation config as the Stack lease. |
| Native bind/reload listener snapshot race | **Code fix present; execution unverified** | Lifecycle locking spans reload publication/address update; native bind snapshots config and reserves Binding under the same lock. |
| JS request cancellation / `c.signal` | **Open** | Deadline cleanup and response-stream teardown are covered. A peer disconnect while a handler is still running, before it returns a response body, is not independently propagated to the framework signal. |
| Unknown HEAD length emitted as `Content-Length: 0` | **Resolved in branch** | HEAD only emits a length when an explicit or computed representation length exists. |
| Imperative registration recorded before apply | **Resolved in branch** | Apply and publish precede appending the imperative replay record. |
| Unsafe declarative route method keys | **Code fix present; execution unverified** | Method tokens are validated and known verbs use an explicit dispatch allowlist. |
| SmartRouter emptied by a route rejected everywhere | **Code fix present; execution unverified** | Rejected registrations preserve the prior router set; regression coverage exists. |
| Adapter drain policy diverged | **Configurable in PR #5** | N-API `Server` accepts `drainTimeoutMs` (0–60000, default 2000) and native Rust `Server` exposes `.drain_timeout(Duration)`. The N-API value is fixed at Server construction so reload cannot silently alter listener policy. |
| Per-route and total route compilation limits | **Improved; execution unverified** | Raw patterns, generated regexp source, and expanded route count are capped. This revision additionally caps aggregate retained pattern-source bytes at 1 MiB in both RegExpRouter and TrieRouter and adds rejection tests. This is a conservative source-byte budget, not a direct measurement of regex-engine heap usage. |
| N-API File metadata errors reported as empty files | **Narrow fix resolved** | Missing paths preserve the API's zero-size behavior; other metadata failures are returned. |
| Rooted filesystem capability | **Partially resolved in PR #6** | New RootedFs opens a directory once and uses descriptor-relative openat/renameat/unlinkat with O_NOFOLLOW on Unix. Adversarial tests cover traversal, leaf/parent symlink escapes, symlink replacement/deletion, and root-handle stability. Other platforms fail closed. The existing ambient-path File facade remains for compatibility and is marked deprecated, so unrestricted access is not yet removed. |
| Blocking start requested during stop | **Code fix present; execution unverified** | The overlay retries after an in-progress stop and has an overlap regression test. |
| A/B/C conformance gates | **Not reviewed** | `spec-v2-draft.md` and `CONTEXT.md` are absent at the requested paths on this branch, and repository code search did not find them. Do not claim spec-v2 conformance without the normative documents. |

## LazyFile / BlobSource scope

The TypeScript and Rust URI parsers and nested slice resolvers remain pure reference implementations. RootedFs is a separate N-API filesystem capability; it is not yet wired into LazyFile / BlobSource. HTTPS and Git HTTPS adapters remain unimplemented.

## Verification

- RootedFs and adversarial Rust / TypeScript tests are committed to this PR branch.
- I inspected the updated source and public API wiring after the writes.
- I did **not** run cargo test, cargo check, TypeScript typechecking/tests, formatting, or CI. The available GitHub operations do not provide a repository checkout or local test runner.
- No passing check should be inferred from the existence of committed tests.

## Opinion

The aggregate regex-source budget remains enforced, PR #5 configures the graceful-drain bound, and PR #6 adds a Unix descriptor-rooted filesystem capability. The legacy File API still has ambient path authority, and RootedFs is not yet integrated into LazyFile / BlobSource. Request-disconnect cancellation and missing normative spec documents also prevent full review sign-off.

**Keep PR #1 draft and unmerged.** A production-ready verdict requires: (1) a transport-to-handler disconnect cancellation path with tests for disconnect before response creation, (2) removal of the ambient-path File API in a breaking release or an enforceable migration plan, plus a Windows handle-relative implementation, (3) integration of RootedFs with LazyFile / BlobSource, (4) the actual A/B/C normative spec documents and gate-by-gate evidence, and (5) exact-head TypeScript and Rust CI.
