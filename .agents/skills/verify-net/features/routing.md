# routing — verified
Drive: `new Server({router:new RegExpRouter()})`; get/post/use/route/basePath;
`await app.request("/posts/9?page=2")`.
Observe: param+query "9 page 2"; POST json 201; route("/books") sub-app;
basePath("/v2"); notFound 404 "missing"; onError 500 with err.message;
custom methods (QUERY) work in-process per examples/server.ts smoke.
verified_sha: a74e684
