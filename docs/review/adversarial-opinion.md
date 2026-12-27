# Adversarial review opinion — LazyFile / BlobSource

**Verdict: do not ratify or merge this proposal yet.** The API direction is reasonable, but URI parsing and range resolution are security-sensitive boundary code. A pure reference implementation is useful; it is not evidence that the adapters or server lifecycle conform.

## Scope and evidence

This opinion covers the pure URI parser and nested slice arithmetic in this proposal, together with the adversarial findings supplied in the review conversation. It does not claim that I independently reproduced the JavaScript server/network split, native Rust behavior, or the full test suite. The reported feat/activeslot-specificity head (0963722) could not be fetched through the connected repository view in this session, and no dependency installation or CI execution was available.

## Parser and range review

The initial reference parser has cross-language gaps that need explicit regression coverage: HTTPS URLs with a query but no explicit path, malformed authorities and ports, Git ref validation, empty repository path components, malformed percent escapes, encoded separators, and deeply nested slice arithmetic. The TypeScript and Rust implementations must consume identical fixtures and agree on all accepted and rejected inputs.

The resolver contract is: each slice is relative to the prior view; offsets are clamped; ranges are half-open; reversed ranges become empty at the normalized start; and arithmetic must never wrap. The JavaScript-facing size domain must be explicit because JavaScript numbers cannot exactly represent arbitrary u64 values. URI parsing remains separate from authorization: a valid file URI must still be constrained by the granted filesystem root, redirects must be re-authorized, and HTTPS range responses must be validator-checked.

## Remaining blockers

1. Run TypeScript type-checking and the actual vite-plus tests on the PR head.
2. Run cargo fmt, cargo test, cargo check --all-targets, and the wasm target check on the same head.
3. Add differential/property tests feeding identical URI and slice vectors to both implementations, including percent-encoded UTF-8, malformed authorities and ports, duplicate and unknown Git keys, invalid Git refs, deeply nested slices, and i64::MIN.
4. Test filesystem-root containment, redirect re-authorization, HTTPS range validation, source mutation detection, and cancellation at the adapter boundary.
5. Treat the reported ActiveSlot/reload split, stale handles, failed-registration persistence, route-key dispatch, HEAD/cancellation, env serialization, duplicate-route precedence, and router selection issues as unverified blockers until each has a focused regression test on 0963722 and a passing CI run. Require in-process and network dispatch to agree after every register/reload sequence, including registration through pre-reload handles.

## Opinion

The previous proposal's baseline was stale and did not justify a verified or ratified status. The server findings are credible and serious enough to block approval, but I cannot honestly label them independently reproduced from this repository snapshot. Keep this PR draft and unmerged until the implementation is tested on the exact moving head and the blockers above are closed.
