# routers — verified
Drive: for each of TrieRouter/RegExpRouter/SmartRouter:
new Server({router}), get("/u/:id"), request("/u/42").
Observe: "42" from all three. verified_sha: a74e684
