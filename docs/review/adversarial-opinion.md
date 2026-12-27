# Adversarial review opinion — LazyFile / BlobSource and Server reload

**Verdict: do not ratify or merge until CI passes.** The PR now includes a targeted fix for the two reported Server registration/reload defects, but the fix has not been built or executed in this environment.

## Server findings and changes

The review reported that (1) registrations made through Server methods after reload updated only the TypeScript builder, not the native listener's ActiveSlot, and (2) a Stack/basePath handle captured before reload could publish stale routes.

The current implementation on `feat/activeslot-specificity` has a native `replaceStack` publication API. This PR now:

- Routes Stack-compatible handles as real native Stack registration views, with their methods decorated to delegate through the owning Server. This preserves N-API class identity for APIs such as `route()` and `mount()` while avoiding stale builders. A handle captured before reload resolves methods against the Server's current generation rather than retaining the old builder.
- Makes `basePath()` return the same kind of delegating view, including views captured before reload.
- Publishes every imperative registration to the native Server slot via `replaceStack(current)`, in addition to recording it for future Keep reloads.
- Keeps a stable identity for `server.stack` across reloads.
- Adds a regression test that registers after reload, then registers again through pre-reload `stack` and `basePath` handles, and checks both in-process and network dispatch. It also checks that the replaced route table does not reappear.

These changes address the two reported failure mechanisms at the TypeScript overlay boundary. They do not prove the absence of other ActiveSlot, listener, or concurrency defects.

## Evidence and remaining blockers

The implementation was rebased onto the reported `0963722` head, and PR #1 is intended to target `feat/activeslot-specificity` so its diff remains scoped to the proposal and fix.

No package install, TypeScript test run, Cargo test, or CI execution was available here. The regression test is added but **not yet run**. Require a passing run on the exact PR head before approval.

The earlier LazyFile / BlobSource URI and range reference code remains pure reference logic only. It does not implement filesystem, HTTPS, or Git adapters, does not authorize file access, and does not establish adapter-level consistency or cancellation behavior.

## Opinion

The two reported reload/registration defects have been addressed in code and covered by a focused regression test, but their fix remains unverified until CI executes. Keep this PR draft and unmerged pending exact-head TypeScript and Rust checks, differential URI/range tests, and review of the remaining routing, lifecycle, cancellation, env, and HEAD findings.
