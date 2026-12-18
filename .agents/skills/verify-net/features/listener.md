# listener — verified
Drive: `new Server({port:0,host:"127.0.0.1"})`, get /ping, `await start()`,
fetch http://127.0.0.1:<port>/ping, `await stop()`.
Observe: port > 0, "pong", listening true→false.
Gotcha: process does not exit after stop (see SKILL.md Findings); handler
timeout opt-in via timeoutMs → 504 (not driven here).
verified_sha: a74e684
