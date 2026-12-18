# middleware — verified
Drive: `net.cors({origin,maxAge})`, `net.secureHeaders()`, `net.requestId()`,
`net.etag()`, `net.logger(fn)`, `net.bearerAuth("token-123")`,
`net.bodyLimit(4)` via server.use("/*", ...).
Observe: ACAO echo + Vary Origin; HSTS/nosniff/SAMEORIGIN etc; x-request-id
req-1; weak etag; logger lines captured; bearer 401 without / 200 with;
oversize body 413. JS middleware discarding inner 401/413/204/304 was fixed
in a74e684 — re-drive those statuses after middleware changes.
verified_sha: a74e684
