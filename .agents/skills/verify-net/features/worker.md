# worker — unverified: no miniflare runtime drive
examples/worker exists (wrangler.toml); Server<worker::Env> compiles and
wasm check proven 2026-12-17 and again at 4959a1b (the core still
compiles for wasm32), but no live Worker runtime drive yet.
Drive route when available: wrangler/miniflare dev, fetch routes, compare
with native dispatch. The Worker adapter now streams bodies in and out
over a web ReadableStream; that path is unproven until it is driven.
verified_sha: 4959a1b
