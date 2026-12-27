# client — verified

Drive: `new Client({baseUrl, fetch: (i,init)=>stack.request(i,init),
middleware:[net.logger(fn), async (c,next)=>{await next(); c.header("x-client","1")}]})`,
`client.get("/ping")`; and default fetch transport against
`stack.serve({port:0})` listener, streamed response body.
Observe: 200 pong, x-client header, logger lines; streamed chunks
concatenate. Client is a Stack over transport, not a hierarchy;
middleware supplied up front (registration order). verified_sha: pending
