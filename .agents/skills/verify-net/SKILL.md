---
name: verify-net
description: Feature map for @alloy-ts/net — how to drive each user-facing feature live and what to observe. Load before claiming a net change works.
---

# Verify @alloy-ts/net — feature map

Driven live 2026-12-18 at `4959a1b` (branch feat/streaming-bodies; main
= 3188cf0). Launch: `node --import @oxc-node/core/register <script.ts>`
from repo root, importing `src/main.ts`; in-process via
`app.request(path, init?, env?)`, real socket via `stack.serve({port:0,
host:"127.0.0.1"})`, `await server.listen()` returns bound port (or blocking
`await server.start()`, resolves on stop; `server.ready` for port). Doctor: `EXAMPLE_SMOKE=1 node --import
@oxc-node/core/register examples/server.ts` exits 0.

## Features

- [routing](features/routing.md) — verified
- [context](features/context.md) — verified
- [middleware](features/middleware.md) — verified
- [client](features/client.md) — verified (stack over transport)
- [listener](features/listener.md) — verified (teardown finding below)
- [serve-overlay](features/serve-overlay.md) — verified (serve/new Server, app surface, blocking start)
- [static](features/static.md) — verified via example server
- [web-primitives](features/web-primitives.md) — verified (File gotcha)
- [routers](features/routers.md) — verified (Trie/RegExp/Smart)
- [streaming](features/streaming.md) — verified (new: streaming bodies
  and server-sent events)
- [worker](features/worker.md) — unverified: no miniflare runtime drive

Removed: node:fs helper functions (`fsReadFileSync` etc.) — filesystem
access is downstream's `node:fs`, not net's surface. Blob/File stay.

## Findings

- After `start()` + fetch + `stop()` (listening=false) the Node process does
  not exit; reproduced minimal, also with `connection: close`. Event loop
  held by something stop() does not release. Drive scripts need explicit
  exit/timeout until fixed.
- `File` is path-based, not web-standard: `new File(path, {type})`;
  `new File(["xyz"], "x.txt")` throws StringExpected.
- JS static serving is example code (`examples/server-static.ts`), not an
  export; `serve_static` middleware is native-Rust only.
- The format gate (`vp check`) reports 18 files on main as unformatted
  with the pinned vite-plus 1.6.0: the committed style is 80 columns,
  the tool now writes 100. Not caused by this branch; the streaming
  change follows the committed style.
