# serve-overlay — verified
Drive: `serve({port:0, hostname:"127.0.0.1", middleware:[header layer],
routes:{"/ping":c=>c.text("pong"), "/users/:id":req=>new Response(req.params.id),
"/status":new Response("OK"), "/posts":{GET,POST echo body},
"/boom":throws}, fetch:404 fallback, error:500 handler})`,
`await server.ready`, live fetch each route, `server.reload({routes})`,
fetch again, `await stop()`. `createServer(stack)` + `listen(0,"127.0.0.1")`
+ late route registration + `close()`; `createServer(handler)` +
`listen({port:0})` + `stop()`.
Observe: pong + x-overlay header, param "42", static OK twice,
list / created:hello, fallback 404, handled:boom 500; after reload
pong-2 on same port and old route 404; listening true→false;
instanceof Server; net.serve/net.createServer attached;
websocket/idleTimeout options throw.
Gotcha: binding is async — await server.ready for the bound port.
verified_sha: pending
