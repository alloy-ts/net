# Remaining adversarial remediation (PR #3)

Status: **planning scaffold; implementation is not yet complete**.

This follow-up is intentionally based on the same reviewed baseline as PR #1
(`feat/activeslot-specificity`, commit
`096372206a7400a4dbe2231825eadc91dbf91c0ed44da5f9a272b25aed7e3703`).
It must not duplicate PR #1's generation-publication, listener lifecycle,
HEAD length, route-budget, metadata-error, or LazyFile reference changes.

## 1. Transport disconnect cancellation

- [ ] Identify the earliest transport signal that detects a peer disconnect
      while handler dispatch is still pending and before a response body exists.
- [ ] Connect that signal to the per-request cancellation token exposed as
      `c.signal`; preserve timeout and response-reader cancellation semantics.
- [ ] Ensure the first terminal event wins and cancellation is idempotent.
- [ ] Add adapter-level tests for disconnect-before-response, disconnect
      during response streaming, timeout/disconnect races, and normal completion.
- [ ] Verify that cancellation does not affect unrelated requests.

## 2. Rooted filesystem capability

- [ ] Replace unrestricted path-based File authority with an explicitly
      configured root capability, or remove/deprecate unsafe entry points.
- [ ] Use handle-relative operations and platform-appropriate no-follow /
      beneath-root semantics to prevent symlink escapes and TOCTOU races.
- [ ] Ensure read, write, and delete all use the same authority boundary.
- [ ] Reject absolute paths, traversal, and unsupported path forms at the
      capability boundary; URI parsing alone is never authorization.
- [ ] Add adversarial tests for symlink escape, parent replacement races,
      path traversal, missing files, and each operation's authorization.

## 3. Shared configurable drain policy

- [ ] Define one public drain-timeout configuration with documented units,
      default, bounds, and behavior when the deadline expires.
- [ ] Thread it through native and N-API adapters from the same lifecycle
      configuration.
- [ ] Add tests proving both adapters honor custom values, timeout behavior,
      and idempotent stop/restart transitions.

## 4. Spec conformance

- [ ] Obtain the normative A/B/C specification and context documents.
- [ ] Map each normative requirement to implementation evidence and a test.
- [ ] Mark unavailable requirements explicitly; do not claim conformance
      without the source specification and exact-head test evidence.

## Verification gate

No item above is considered fixed until implementation and focused tests are
committed. Before this PR can leave draft, run the exact-head TypeScript and
Rust checks, adapter integration tests, formatting, and CI. Record commands,
commit SHA, and outcomes here. A blocked or unavailable test run is not a pass.
