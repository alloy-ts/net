# Adversarial review opinion — PR #5 graceful-drain timeout

**Implementation review target:** PR #5 branch `fix/remaining-review-findings-pr5`; N-API behavior-test commit `9583e9d8bbe96262ba5ef8bd6f901c199d0987e652e20faa8560da898559c13f`.

**Verdict: do not merge until the new adapter tests execute successfully and exact-head CI passes.** The implementation and test coverage are now materially improved. The remaining gap is execution evidence, not the previously identified N-API type-conversion defect.

## Findings

### Resolved in the current PR #5 head

1. **N-API option type validation:** the constructor now checks property presence with `has_named_property` before reading `f64`. A present string, boolean, object, null, or other non-number fails conversion instead of silently selecting the default. It also checks finiteness and the 0–60000 ms range at the native boundary.
2. **Rust/JavaScript range contract:** the documentation now explicitly says the Rust builder accepts any `Duration`, while the JavaScript option is bounded to 60 seconds. This is a deliberate API difference rather than a falsely claimed identical range.
3. **Branch relationship:** PR #5 is based on the exact PR #1 head it extends; no rebase is indicated by the reviewed refs.

### Still open

1. **N-API adapter behavior coverage has now been added.** `src/serve-overlay.test.ts` exercises completion within the grace period, forced close at the configured deadline, and zero-duration termination through the public N-API-backed `Server` surface. These tests are committed but have not yet been executed.
2. **Native Rust adapter behavior was also untested.** This PR adds real-listener integration tests for (a) graceful completion of an in-flight request before the deadline, (b) closing a stuck request at the configured deadline, and (c) zero-duration immediate cutoff. These tests are committed but have not been executed in this environment.
3. **Execution remains unverified for both adapters.** The N-API suite now includes the zero-duration case; neither the N-API tests nor the native Rust integration tests have been run in this environment.
4. **CI workflow manifest has been added, but no run is visible yet.** `.github/workflows/ci.yml` defines a Linux Node 24 + Rust stable job running `npm ci --ignore-scripts` and `npm run ci -- build check test`. GitHub currently reports no workflow runs or commit statuses for the manifest commit; test execution and required checks remain unverified.

## Code assessment

- The new Rust timeout is copied into the serve future and starts only after the shutdown signal is observed. That is the expected graceful-drain model.
- The N-API timeout is read from the per-server inner state when stopping and applied to the server task. Its native type/range validation now fails closed.
- The native Rust API intentionally has a wider range than JavaScript; callers of the Rust builder own that policy.
- The new option is immutable across reload, avoiding a live listener-policy mutation.

No additional production-code change is justified by the reviewed diff alone. The PR now supplies N-API and native Rust coverage for positive drain, deadline expiry, and zero duration. The tests must still compile and pass on the exact PR head.

## Disposition

Keep PR #5 draft. Do not merge it until the new CI workflow runs on the exact combined head and the N-API tests, native Rust integration tests, and repository TypeScript/Rust checks all pass. This verdict concerns PR #5 only; PR #1 retains its separate unresolved security, cancellation, specification, and integration findings.
