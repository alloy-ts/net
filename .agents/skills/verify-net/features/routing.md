# routing — verified
Drive: `new Server({router:new RegExpRouter()})`; get/post/route/
basePath; `await app.request("/posts/9?page=2")`.
Observe: param+query "9 page 2"; POST json 201; route("/books") sub-app
"book 7"; basePath("/v2") "pong v2"; notFound 404 "missing"; onError 500
with err.message ("boom").
verified_sha: 4959a1b
