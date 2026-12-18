# streaming — verified

Drive: `new Server()`, `app.get("/stream", c => c.body(readableStream))`;
`await app.request("/stream")` and read `response.body`; real listener
over `fetch`; `streamSSE(c, async s => s.writeSSE({...}))`.

Observe: `response.body` is a `ReadableStream`; reading it yields the
chunks in order ("chunkchunkchunk"); the listener answers with
`transfer-encoding: chunked` and the payload "xyxyxyxy"; the SSE
response has `content-type: text/event-stream` and the frames
`id: 1\nevent: tick\nretry: 1000\ndata: one\n\ndata: two\n\n:
heartbeat\n\n`.

Gotcha: a JavaScript `Response` always has a `ReadableStream` body,
even one built from a string, so the body cannot be told apart by
type. The helpers that build a response from bytes mark it; anything
else is treated as a stream. `c.text`/`c.json`/`c.html` therefore
stay buffered (the response keeps its content-length), while
`new Response(stream)` streams.

verified_sha: PENDING
