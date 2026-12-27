# Rooted filesystem capability

## API

The native `net.FileRoot` class is an explicit filesystem authority. Its `openSource()` method returns a pinned native file handle used by the lazy `BlobSource` adapter:

```ts
import { FileRoot } from "@alloy-ts/net";

const files = new FileRoot("/srv/app-data"); // trusted configuration
await files.createDirAll("uploads");
await files.write("uploads/report.txt", "hello");
const bytes = await files.read("uploads/report.txt");
await files.removeFile("uploads/report.txt");
```

All child paths are relative to the root selected at construction. The implementation retains an open directory handle and never authorizes a request by joining it to an ambient path and reopening the result. Unix resolves each component with descriptor-relative `openat` calls and rejects symlinks with `O_NOFOLLOW`. Windows uses cap-std's handle-relative directory operations, which prevent reparse-point resolution from escaping the root; in-root reparse points may be followed.

## Security contract and limits

- Child paths must be non-empty, relative, and contain no empty, `.`, `..`, NUL, or backslash components. Absolute paths and ambiguous separators are rejected rather than normalized.
- Directory components are opened as directories with symlink following disabled. A directory renamed or replaced after it has been opened does not retarget the held descriptor.
- Reads require regular files. Writes create a fresh temporary regular file with mode `0600` in the pinned parent directory, sync it, then replace the destination with descriptor-relative `renameat`. A destination symlink is replaced as an entry rather than followed. Directory creation is descriptor-relative and rejects symlinks.
- `exists` returns `false` only for a missing file; symlinks and non-regular entries remain errors. `size` reports the opened regular file's byte length.
- `stream` opens the file through the same rooted capability and emits bounded 64 KiB chunks. `FileRoot.openSource()` pins the opened file handle for later range reads, so atomic pathname replacement cannot retarget an existing lazy source; size and modification time are checked during reads to detect common in-place mutations. `removeFile` unlinks one directory entry and does not recurse. Directory deletion is deliberately not exposed.
- The configured root path is trusted configuration. Its parent directories and the root itself must not be concurrently controlled by an attacker while the capability is being initialized.
- The root's contents must not be writable by an untrusted party. A hard link inside the root can name an inode also reachable elsewhere; this API confines path traversal, not inode provenance. Do not use a shared attacker-writable directory as a write capability.
- Unix uses descriptor-relative `openat`/`renameat` operations. Windows uses `cap-std` directory handles and its handle-relative Windows implementation; descendant paths are resolved beneath the opened directory and reparse-point resolutions cannot escape the root. Windows may resolve reparse points that remain inside the root, unlike the stricter Unix no-symlink policy. The Windows root handle is held without delete sharing, so renaming the configured root while the capability is live is rejected. Other targets fail closed with `Unsupported`; no path-based fallback is attempted.
- This is a separate capability API. The existing `File` constructor remains path-based for compatibility and is **not** made safe by this addition. Callers must explicitly migrate to `FileRoot` for confined access.

## Deliberately deferred

The local `FileRoot` adapter now exposes a JavaScript `BlobSource` through `RootedFileCapability` and `createIo()`. It supports lazy open, pinned file identity across atomic path replacement, nested Blob-style range views, bounded streaming, and `maxBytes` enforcement for `arrayBuffer()`. HTTPS and Git HTTPS adapters, metadata identity beyond size/mtime checks, recursive deletion, and transparent retrofit of the legacy Web-compatible `File` class remain deferred.

## Adversarial test coverage

Rust unit tests exercise absolute/traversal/dot path rejection, symlinked intermediate directories, final symlink read/write rejection, atomic symlink replacement, symlink deletion, concurrent leaf-symlink swaps, root rename stability, and ordinary nested read/write/delete. TypeScript tests exercise the public N-API boundary, metadata and streaming methods, path rejection, and symlink replacement/deletion. Windows tests exercise path-prefix/ADS rejection, atomic writes, rooted reads, outside-root reparse-point rejection (when symlink privileges are available), and root-handle pinning. Exact-head CI is required before treating this capability as production-ready.
