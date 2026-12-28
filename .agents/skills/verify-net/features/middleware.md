# middleware — verified

Drive: `net.cors({origin,maxAge})`, `net.secureHeaders()`, `net.requestId()`,
`net.etag()`, `net.logger(fn)`, `net.bearerAuth("token-123")`,
`net.bodyLimit(4)` via server.use("/*", ...).
Observe: ACAO echo of the request origin; nosniff; x-request-id req-1;
weak etag W/"8b05d07b5566bef-2"; 2 logger lines; bearer 401 without the
token; oversize body 413.
Gotcha: body_limit and etag skip streamed bodies: the limit needs a
length it can see, the validator needs the whole body. See
features/streaming.md.
verified_sha: 4959a1b
