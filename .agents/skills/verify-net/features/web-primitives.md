# web-primitives — verified

Drive: new Request(url,{method,body}), new Response(body,{status,headers}),
new Blob(["abc"],{type}), new Headers({...}), new File(path,{type}).
Observe: method/body round-trip; status/headers; blob size 3 text "abc";
file text from disk.
Gotcha: File takes a filesystem path/URL, NOT web-standard parts+name —
new File(["xyz"],"x.txt") throws StringExpected.
verified_sha: a74e684
