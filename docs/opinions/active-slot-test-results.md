# ActiveSlot / FFI verification run record

**Latest result (2026-12-28): project checks and test suites pass; package build is blocked at declaration packaging because `tsgo` is unavailable. Gate A/B/C conformance remains open.**

- Repository: `alloy-ts/net`
- Branch: `fix/review-followups`
- Base: `6e3af2b` is one commit atop `c4248338`, not a merge.
- The cited 31-format-failure count is historical; the current `npm run check` reports all 72 files correctly formatted.

## Current verification

| Command | Result |
| --- | --- |
| `cargo fmt --check` | PASS |
| `npm run check` | PASS — Vite checks, TS declaration typecheck, and `cargo check --all-targets`; non-fatal lint/Cargo warnings were printed. |
| `npm test` | PASS — 36 script tests, 149 TypeScript tests, 71 Rust tests, and 1 ignored doctest. |
| `timeout 90s pnpm exec vp test --run src/server-listener.test.ts src/server-context.test.ts src/server-platform.test.ts` | PASS — 17 tests. |
| `CARGO_INCREMENTAL=0 cargo test native::tests::native_listener_head_only_keeps_explicit_content_length -- --nocapture` | PASS — raw-wire native HEAD regression. |
| `CARGO_INCREMENTAL=0 node --import @oxc-node/core/register build.ts` | PASS — native addon compiled. |
| `npm run build` | BLOCKED after native compilation, during `vp pack`: TypeScript Go (`tsgo`) is not installed, so declaration packaging cannot complete. |

The raw-wire HEAD regressions verify that both listener adapters omit an inferred `Content-Length: 0`, preserve an explicitly supplied length, and send no body. The listener drain regression confirms the response stream is cancelled at the configured cutoff. Credentialed CORS rejects missing or wildcard origins at construction in the Rust and TypeScript suites. Rust SSE uses a bounded one-slot channel and rejects writes when full; the JavaScript SSE tests verify the frame and pending-write limits.

No shared Rust/TypeScript conformance fixture suite was found in the repository (only TLS test fixtures were present). Therefore the green implementation tests do **not** close Gate A/B/C. Lifecycle reload during `Binding`/`Stopping` remains open/non-conforming until its contract and shared fixtures exist and pass in both languages. No missing canonical v2 outcome table was invented or copied.

## Historical blocked checkout (2026-12-27)

A previous shallow-clone attempt targeted `feat/activeslot-specificity` at revision `1fca38f2704b39f2100b386fbb4b05db70455a59be6a005e1c9234258981b279`. It failed because that execution environment could not resolve `github.com`; dependencies and tests were unavailable there. That result is historical and is superseded for this fix-branch checkout by the current results above.
