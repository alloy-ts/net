# Server review blockers — PR #2

**Scope:** PR #2 was originally opened against the verified `main` baseline (`39a1fc455d170bd4467e22d8043d3db1b433a6f12888096500b001cbd64b4b45`). Its focused File metadata fix and tests have been transplanted onto PR #1's branch so the change can be reviewed and merged there without targeting `main`. The original spec-v2 draft and `CONTEXT.md` were not available at the repository root, so no clause-level conformance verdict is claimed.

## Confirmed defect fixed

### File metadata failures are reported as empty files

- **Severity:** Medium.
- **Evidence:** `src/fs/file.rs`, `File::size`. The original getter returned `0.0` for every `fs::metadata` error, not only `NotFound`.
- **Why it matters:** permission errors, I/O errors, and other metadata failures were silently represented as a valid empty file.
- **Fix:** only `ErrorKind::NotFound` maps to zero; all other errors propagate through the N-API result.
- **Tests added:** missing path returns zero; a three-byte file reports three; a synthetic `PermissionDenied` metadata error remains an error. These tests are committed but have not been executed in this session.

## Lifecycle findings from the original main baseline

### Drain policy

The original review found a mismatch between the two-second N-API stop bound and native Rust graceful shutdown. PR #1 now applies a two-second bounded drain in the native adapter as well. This removes the previously observed adapter mismatch at source level, but the duration is still hard-coded rather than configurable and runtime behavior remains unverified.

### ActiveSlot / reload

The original review found no ActiveSlot generation lease on the then-current `main` baseline. PR #1 adds generation publication/leases and stable registration views, with regression tests committed. This records the historical finding; it is not an independent claim that all concurrency cases have been executed or proven correct.

## Verification boundary

No local Rust/TypeScript commands or CI runs were available in this session. Keep the aggregate change in PR #1 draft until the exact head passes Rust and TypeScript CI and the remaining lifecycle/security review items are addressed.
