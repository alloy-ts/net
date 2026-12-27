# listener — verified

Drive: `stack.serve({port:0,host:"127.0.0.1"})` (Server listener), get /ping on stack, `const port = await server.listen()`,
fetch http://127.0.0.1:<port>/ping, `await stop()`. Blocking form:
`const running = server.start(); await server.ready;` … `await stop(); await running`.
Observe: port > 0, "pong", listening true→false.
Gotcha: process does not exit after stop (see SKILL.md Findings); handler
timeout opt-in via timeoutMs → 504 (not driven here). A streamed response
is written chunk by chunk: transfer-encoding chunked, no content-length.
verified_sha: 4959a1b
