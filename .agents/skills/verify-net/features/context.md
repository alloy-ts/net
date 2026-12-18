# context — verified
Drive: handlers returning c.text/c.json(body,201)/c.html; middleware
`await next(); c.header("x-after","1")`; c.set/c.get + c.env via
app.request(path, init, env).
Observe: x-after header present; json body round-trips; html content-type
text/html. verified_sha: a74e684
