# context — verified

Drive: handlers returning c.text/c.json(body,201)/c.html; middleware
`await next(); c.header("x-after","1")`; c.set/c.get.
Observe: json content-type application/json and body {"ok":true}; html
content-type text/html; charset=UTF-8; x-after header "1"; the variable
set in the handler reads back "ada".
verified_sha: 4959a1b
