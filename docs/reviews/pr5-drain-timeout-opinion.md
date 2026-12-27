# Adversarial review opinion — PR #5 graceful-drain timeout

**Review target:** PR #5, head `a8c831ee11996052dce474c2e85a7befc591a74572c638a26e4091f5da5616af`.

**Verdict: do not merge until adapter behavior is tested and exact-head CI passes.** The configuration implementation is materially improved from the earlier review snapshot. The remaining gap is behavioral evidence, not the previously identified N-API type-conversion defect.

## Findings

### Resolved in the current PR #5 head

1. **N-API option type validation:** the constructor now checks property presence with `has_named_property` before reading `f64`. A present string, boolean, object, null, or other non-number fails conversion instead of silently selecting the default. It also checks finiteness and the 0–60000 ms range at the native boundary.
2. **Rust/JavaScript range contract:** the documentation now explicitly says the Rust builder accepts any `Duration`, while the JavaScript option is bounded to 60 seconds. This is a deliberate API difference rather than a falsely claimed identical range.
3. **Branch relationship:** PR #5 is based on the exact PR #1 head it extends; no rebase is indicated by the reviewed refs.

### Still open

1. **N-API adapter behavior is untested.** The TypeScript tests prove option validation and reload immutability, not that `stop()` allows an active request to finish within the grace period, force-closes a stuck request at the deadline, or treats zero as immediate termination.
2. **Native Rust adapter behavior was also untested.** PR #7 adds real-listener integration tests for (a) graceful completion of an in-flight request before the deadline and (b) closing a stuck request at the configured deadline. These tests are committed but have not been executed in this environment.
3. **Zero-duration behavior lacks a dedicated integration assertion.** The implementation appears to make zero an immediate cutoff, but the public contract should be locked down with adapter tests rather than inferred from the timeout primitive.
4. **Exact-head CI is absent.** GitHub returned no workflow runs for PR #5 head `a8c831e`. No Cargo or TypeScript test execution is claimed here.

## Code assessment

- The new Rust timeout is copied into the serve future and starts only after the shutdown signal is observed. That is the expected graceful-drain model.
- The N-API timeout is read from the per-server inner state when stopping and applied to the server task. Its native type/range validation now fails closed.
- The native Rust API intentionally has a wider range than JavaScript; callers of the Rust builder own that policy.
- The new option is immutable across reload, avoiding a live listener-policy mutation.

No additional production-code change is justified by the reviewed diff alone. The actionable fix is to add deterministic adapter tests and run them; PR #7 supplies native Rust coverage. N-API integration coverage remains a prerequisite for full sign-off.

## Disposition

Keep PR #5 draft. Do not merge it until the native tests in PR #7 and an N-API integration test pass on the exact combined head, and the repository's normal TypeScript/Rust checks complete successfully. This verdict concerns PR #5 only; PR #1 retains its separate unresolved security, cancellation, specification, and integration findings.
