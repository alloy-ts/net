# Review of PR #7: rooted filesystem capability

Reviewed head: a6621d06d42183f08d850a9aac24ac6172db024f4da5ed05880bc0e22aba0991

## Verdict

**Keep draft; do not merge alongside PR #9.** Both PRs introduce a public rooted-filesystem capability with overlapping but different names and contracts: PR #7 adds FileRoot / RootDir, while PR #9 adds RootedFs. Merge should follow consolidation on one capability and one public API, not combine both implementations.

## Findings

### Important: writes are not atomic

RootDir::write opens the destination with O_TRUNC and writes in place. A short write, process crash, or I/O error can leave the prior file truncated or partially replaced. PR #9's same-directory exclusive temporary file followed by descriptor-relative rename is a stronger replacement model and should be preferred; PR #10 carries that model to Windows using handle-relative rename.

### Important: whole-file reads are unbounded

RootDir::read reads the entire file into a Vec, and the N-API method returns it as one Buffer. A caller can request a very large file and exhaust process memory. Add a configured maximum for explicit buffering and make streaming/range reads the scalable path. PR #10 caps RootedFs.read at 16 MiB and adds pinned RootedFile range/stream access.

### Integration gap: no LazyFile / BlobSource adapter

The PR #7 API exposes read/write/createDirAll/removeFile but no stable opened-file handle, metadata/stat, range read, or stream method. It therefore cannot satisfy the proposed BlobSource contract or keep file identity stable across stat/slice. It is a rooted filesystem primitive, not completion of LazyFile.

### Security scope must remain explicit

The documentation correctly calls out trusted root initialization, non-attacker-writable root contents, and hard-link provenance. Those caveats are important: path confinement is not a guarantee of inode provenance. The ambient-path legacy File API is unaffected and remains a separate compatibility/security issue.

### Platform gap is accurately disclosed

The non-Unix implementation fails closed. Windows handle-relative operations are not present in PR #7; PR #10 adds a separate Windows backend for the consolidated RootedFs API.

## Positive findings

- The Unix implementation retains an opened root directory descriptor.
- Intermediate and final child components are opened without following symlinks.
- Child path validation rejects absolute paths, traversal, dot, empty, NUL, and backslash components.
- removeFile unlinks one directory entry and does not recurse.
- Rust tests cover several traversal, symlink, and root-rename invariants.

## Recommendation

Supersede the duplicate FileRoot API with the consolidated RootedFs API in the PR #9 → #10 stack. That stack now includes atomic replacement writes, bounded buffering, pinned-file range/stream access, and a Windows handle-relative backend. Exact-head Unix/Windows CI remains mandatory before removing draft status.