# static — verified (example server)

Drive: `createStaticServer(dir,{port:0})` from examples/server-static.ts;
fetch /data.json, /, /missing.json.
Observe: application/json content-type; the JSON body round-trips;
index.html at /; 404 on miss.
Gotcha: this is example code, not a package export; native serve_static(root)
middleware is Rust-only, confines paths to root, misses fall through. The
native serve_static now streams the file from disk (the Rust test asserts
the body is a stream).
verified_sha: 4959a1b
