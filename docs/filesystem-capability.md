# Rooted filesystem capability

## API

The native `net.FileRoot` class is an explicit filesystem authority:

```ts
import { FileRoot } from "@alloy-ts/net";

const files = new FileRoot("/srv/app-data"); // trusted configuration
await files.createDirAll("uploads");
await files.write("uploads/report.txt", "hello");
const bytes = await files.read("uploads/report.txt");
await files.removeFile("uploads/report.txt");
```

All child paths are relative to the root selected at construction. The implementation retains an open directory descriptor and resolves each path component with descriptor-relative `openat` calls. Intermediate and final symlinks are rejected with `O_NOFOLLOW`. The implementation does not authorize by joining strings, calling `canonicalize` on a request path, and reopening the result.

## Security contract and limits

- Child paths must be non-empty, relative, and contain no empty, `.`, `..`, NUL, or backslash components. Absolute paths and ambiguous separators are rejected rather than normalized.
- Directory components are opened as directories with symlink following disabled. A directory renamed or replaced after it has been opened does not retarget the held descriptor.
- Reads and writes require regular files. Writes create files with mode `0600`; existing final symlinks are rejected. Directory creation is descriptor-relative and rejects symlinks.
- `removeFile` removes one directory entry and does not recurse. Directory deletion is deliberately not exposed.
- The configured root path is trusted configuration. Its parent directories and the root itself must not be concurrently controlled by an attacker while the capability is being initialized.
- The root's contents must not be writable by an untrusted party. A hard link inside the root can name an inode also reachable elsewhere; this API confines path traversal, not inode provenance. Do not use a shared attacker-writable directory as a write capability.
- The first backend is Unix-only. Other targets fail closed with `Unsupported`; no path-based fallback is attempted.
- This is a separate capability API. The existing `File` constructor remains path-based for compatibility and is **not** made safe by this addition. Callers must explicitly migrate to `FileRoot` for confined access.

## Deliberately deferred

The API does not yet expose a lazy `BlobSource`, streaming reads, metadata validators, recursive deletion, or Windows handle-relative operations. It also does not transparently retrofit the legacy Web-compatible `File` class. Those require separate compatibility and lifecycle work.

## Adversarial test coverage

Rust unit tests exercise absolute/traversal/dot path rejection, symlinked intermediate directories, final symlink read/write rejection, root rename stability, and ordinary nested read/write/delete. TypeScript tests exercise the public N-API boundary and path rejection. Exact-head CI is required before treating this capability as production-ready.
