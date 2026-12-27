# Review of PR #7: rooted filesystem capability

Reviewed initial head: a6621d06d42183f08d850a9aac24ac6172db024f4da5ed05880bc0e22aba0991

Follow-up review head: 26ba50a9c2c7e82e7fe4b2bc83f7a2766605da7c928c9a0d8fbf6f76b1f2666e

Latest re-review head: eac7a20695a84701e880cf698346ad8fc094f28d9a2252384a4cf9a83cefa7b7

## Verdict

**Keep draft; do not merge alongside PR #9.** Both PRs introduce a public rooted-filesystem capability with overlapping but different names and contracts: PR #7 adds FileRoot / RootDir, while PR #9 adds RootedFs. Merge should follow consolidation on one capability and one public API, not combine both implementations.

## Findings

### Resolved in the current head: atomic writes

The current PR #7 head no longer opens the destination with O_TRUNC. It writes an exclusive temporary file and renames it relative to the pinned parent directory. This resolves the original partial-write finding on Unix; Windows also uses a temporary file and cap-std directory-relative rename.

### Important: whole-file reads are still unbounded

RootDir::read on both Unix and Windows reads the entire file into a Vec, and the N-API method returns it as one Buffer. A caller can request a very large file and exhaust process memory. Add a configured maximum for explicit buffering and make streaming/range reads the scalable path. PR #10 caps RootedFs.read at 16 MiB and adds pinned RootedFile range/stream access.

### Integration gap: no LazyFile / BlobSource adapter

The PR #7 API exposes read/write/createDirAll/removeFile but no stable opened-file handle, metadata/stat, range read, or stream method. It therefore cannot satisfy the proposed BlobSource contract or keep file identity stable across stat/slice. It is a rooted filesystem primitive, not completion of LazyFile.

### Security scope must remain explicit

The documentation correctly calls out trusted root initialization, non-attacker-writable root contents, and hard-link provenance. Those caveats are important: path confinement is not a guarantee of inode provenance. The ambient-path legacy File API is unaffected and remains a separate compatibility/security issue.

### Platform gap is accurately disclosed

The non-Unix implementation fails closed. Windows handle-relative operations are not present in PR #7; PR #10 adds a separate Windows backend for the consolidated RootedFs API.

## Positive findings

- The Unix implementation retains an opened root directory descriptor.
- The current head uses an exclusive temporary file and atomic rename for replacement writes.
- It adds exists(), size(), and bounded 64 KiB stream() methods.
- It adds a native openSource()/FileRootSource object with pinned handle, stat, range streaming, and close.
- Windows now uses cap-std directory handles and documents its distinct reparse/root-rename behavior.
- Rust tests cover traversal, symlink, atomic replacement, stream, and root-handle invariants.

## Recommendation

Consolidate on one public API rather than merging both FileRoot and RootedFs. Before merging current PR #7: regenerate Cargo.lock for cap-std, cap RootDir.read buffering, document the in-place mutation caveat for pinned FileRootSource, update the stale PR description, and pass exact-head Unix/Windows CI. PR #7 now contains its own TypeScript LazyFile/Io adapter; PR #9 → #10 contains a competing RootedFs adapter and should not be merged as a second public capability.
