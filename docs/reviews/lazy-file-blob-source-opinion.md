# Adversarial review opinion — LazyFile / BlobSource and Server reload

**Verdict: do not merge.** PR #1 contains useful correctness fixes, and this revision adds an explicit aggregate route-pattern budget. It is not a complete closure of the review findings: request-disconnect cancellation and filesystem capability isolation remain open, the drain timeout is still fixed rather than configurable, and the repository's requested A/B/C spec gates could not be located. No build or test suite was executed against this exact head.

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
| Adapter drain policy diverged | **Partially resolved** | N-API and native paths use the same two-second hard bound. The bound is still hard-coded and not configurable. |
| Per-route and total route compilation limits | **Improved; execution unverified** | Raw patterns, generated regexp source, and expanded route count are capped. This revision additionally caps aggregate retained pattern-source bytes at 1 MiB in both RegExpRouter and TrieRouter and adds rejection tests. This is a conservative source-byte budget, not a direct measurement of regex-engine heap usage. |
| N-API File metadata errors reported as empty files | **Narrow fix resolved** | Missing paths preserve the API's zero-size behavior; other metadata failures are returned. |
| N-API File arbitrary path access | **Open / security boundary unresolved** | `File` still accepts arbitrary path strings and performs direct filesystem reads, writes, and deletes. The pure URI parser does not authorize access. A safe fix needs an explicit rooted filesystem capability and symlink-safe operations; simply canonicalizing strings or defaulting to cwd would not be a sound boundary. |
| Blocking start requested during stop | **Code fix present; execution unverified** | The overlay retries after an in-progress stop and has an overlap regression test. |
| A/B/C conformance gates | **Not reviewed** | `spec-v2-draft.md` and `CONTEXT.md` are absent at the requested paths on this branch, and repository code search did not find them. Do not claim spec-v2 conformance without the normative documents. |

## LazyFile / BlobSource scope

The TypeScript and Rust URI parsers and nested slice resolvers are pure reference implementations. They do not open resources, grant capabilities, or integrate the existing N-API `File`. Filesystem, HTTPS, and Git HTTPS adapters remain unimplemented. The proposal's security and consistency requirements therefore remain design requirements, not delivered runtime behavior.

## Verification

- The aggregate-budget implementation and regression tests were committed to the PR branch.
- I inspected the updated source after the writes.
- I did **not** run `cargo test`, `cargo check`, TypeScript typechecking/tests, formatting, or CI. The available GitHub operations do not provide a repository checkout or local test runner.
- No passing check should be inferred from the existence of committed tests.

## Opinion

The aggregate regex-source budget is now explicitly enforced in both router implementations, addressing the previously unbounded aggregate-source concern at the input/source level. This does not close the request-disconnect cancellation gap or the File API's arbitrary filesystem authority. The hard-coded drain timeout and missing normative spec documents also prevent a full review sign-off.

**Keep PR #1 draft and unmerged.** A production-ready verdict requires: (1) a transport-to-handler disconnect cancellation path with tests for disconnect before response creation, (2) a rooted File capability with symlink/race-safe read/write/delete semantics or an explicit removal/deprecation of unrestricted access, (3) a documented configurable drain policy or an explicit decision that two seconds is fixed API behavior, (4) the actual A/B/C normative spec documents and gate-by-gate evidence, and (5) exact-head TypeScript and Rust CI.
