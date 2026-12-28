# ActiveSlot / FFI verification run record

**Result: BLOCKED — no test suite executed.**

- Repository: `alloy-ts/net`
- Branch: `feat/activeslot-specificity`
- Revision available for attempted checkout: `1fca38f2704b39f2100b386fbb4b05db70455a59be6a005e1c9234258981b279`
- Date: 2026-12-27

## Attempt

A shallow clone was attempted:

```sh
git clone --branch feat/activeslot-specificity --depth 1 https://github.com/alloy-ts/net.git /tmp/net
```

It failed before checkout because the execution environment could not resolve `github.com`:

```
fatal: unable to access 'https://github.com/alloy-ts/net.git/':
Could not resolve host: github.com
```

As a result, dependencies could not be installed and no test commands were run.

| Command                                     | Result                         |
| ------------------------------------------- | ------------------------------ |
| `npm ci --ignore-scripts`                   | BLOCKED — checkout unavailable |
| `npm run ci -- build check test`            | NOT RUN                        |
| `npm run check`                             | NOT RUN                        |
| `npm test`                                  | NOT RUN                        |
| Native-addon HTTP/stream cancellation tests | NOT RUN                        |
| Cross-target N-API builds                   | NOT RUN                        |

## Interpretation

This is an execution-environment failure, **not** a passing or failing code-test result. The regression tests for HEAD cancellation, HTTP disconnect cancellation, timeout abort, and deadline timer cleanup remain unverified. The branch's Azure Pipelines configuration triggers on `feat/*` pushes, but no Azure run result was accessible from this environment at the time this report was authored.

The next valid verification must run against the exact pushed head and record the Azure pipeline result (or execute `npm ci --ignore-scripts` followed by `npm run ci -- build check test` in a network-enabled checkout). Do not merge on the basis of this report.
