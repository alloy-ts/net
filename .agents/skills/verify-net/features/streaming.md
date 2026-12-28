# streaming — verified

Drive: `new Stack()`, `app.get("/stream", c => c.body(readableStream))`;
`await app.request("/stream")` and read `response.body`; the same route
over the real listener; `streamSSE(c, async s => s.writeSSE({...}))`.
Observe: `response.body` is a `ReadableStream`; reading it yields the
chunks in order ("chunkchunkchunk"); the listener answers
`transfer-encoding: chunked` with the payload "xyxyxyxy"; the SSE
response has `content-type: text/event-stream` and the frames
"id: 1\nevent: tick\nretry: 1000\ndata: one\n\ndata: two\n\n:
heartbeat\n\n".
Gotchas:

- Every web `Response` has a `ReadableStream` body, even one built from
  a string, so the body cannot be told apart by type. The helpers that
  build a response from bytes mark it; anything else is a stream. So
  c.text/c.json/c.html stay buffered (the response keeps its
  content-length) and `new Response(stream)` streams.
- A streamed body is one-shot: the first reader takes it, a second one
  gets "body stream already consumed".
- In the Node listener the request body is a stream, but the in-process
  app.request() path buffers it: a JavaScript Request carries bytes.
  verified_sha: 4959a1b
