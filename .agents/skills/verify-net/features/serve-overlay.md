# serve-overlay — verified by conformance suites below:

# cargo 54/54, TS 119/119 (19 files), build/types/wasm32 exit 0,

# 2026-12-27 on feat/activeslot-specificity.

Drive: `src/serve-overlay.test.ts` conformance suite — specificity
(static beats param), 405 + Allow "GET, HEAD, POST", OPTIONS 405,
HEAD stripped, body-bearing static Response throws (factory rule),
imperative registration survives reload Keep, failed reload keeps
live generation, direct-stack reload throws, in-flight request
drains on old generation, streaming request body answered from
first chunk before stream end, detached next() 500, c.signal
aborts on timeout, listen adopts binding, stop during binding,
restart port 0, serve bind failure rejects ready with no
unhandled rejection, same stack two servers.
Observe: per test assertions; Rust side `active_slot::` tests
(concurrent reload+registration, failed reload, generation lease
through stream body, address patch) and `native::` same-stack
two-servers test.
Gotcha: binding is async — await server.ready for the bound port;
server.port before ready is the configured port. serve() starts
immediately (start() called for you, non-blocking for the caller).
server.stack identity changes on reload. basePath returns a Stack
view, not a Server.
verified_sha: feat/activeslot-specificity (see branch head)
