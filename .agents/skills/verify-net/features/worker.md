# worker — unverified: no miniflare runtime drive
examples/worker exists (wrangler.toml); Server<worker::Env> compiles and
wasm check proven 2026-12-17, but no live Worker runtime drive yet.
Drive route when available: wrangler/miniflare dev, fetch routes, compare
with native dispatch. verified_sha: a74e684
