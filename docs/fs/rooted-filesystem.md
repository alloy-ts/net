# Rooted filesystem capability

Status: **implemented on Unix and Windows targets; other platforms fail closed**.

## API

Construct new RootedFs(rootPath) with an absolute directory path to explicitly grant access to one directory. The root is opened once and retained as a directory handle. Subsequent operations accept only relative paths:

- read(path) — buffer a regular file up to 16 MiB. Larger files must use open(path) and its bounded range/stream API.
- write(path, data) — atomically replace a file; parent directories must exist; new files use mode 0600.
- exists(path) and size(path) — inspect regular files.
- stream(path) — stream in bounded 64 KiB chunks.
- open(path) — pin a regular file handle; RootedFile.readRange is limited to 8 MiB per call, and RootedFile.stream uses bounded 64 KiB chunks.
- delete(path) — unlink one file or symlink entry. It does not recursively remove directories.

Example:

```ts
import { RootedFs } from "@alloy-ts/net";

const files = new RootedFs("/srv/app-data");
await files.write("uploads/avatar.bin", bytes);
const saved = await files.read("uploads/avatar.bin");
```

## Security properties

- Absolute paths, empty components, dot, parent, repeated/trailing separators, NUL, and backslashes are rejected.
- Every parent component is opened relative to the retained directory descriptor with O_DIRECTORY | O_NOFOLLOW.
- The leaf is opened with O_NOFOLLOW; only regular files are accepted for reads.
- Writes create a fresh exclusive temporary regular file in the already-open parent directory and use descriptor-relative renameat to replace the destination. A destination symlink is replaced as a directory entry; its target is not opened or modified.
- Deletes use descriptor-relative unlinkat, removing a symlink entry itself rather than following it.
- Operations remain anchored to the opened directory even if its original path is renamed after construction.

The root constructor is the authority-granting operation and uses the process ambient authority to open the caller-supplied absolute root. Only pass a trusted root path. This is a capability boundary inside the application, not a sandbox for arbitrary native code that can still call std::fs or other ambient APIs.

## Platform and compatibility limits

The Unix backend uses openat/renameat/unlinkat relative to pinned directory descriptors. The Windows backend uses NtCreateFile relative to pinned directory handles, OBJ_DONT_REPARSE, FILE_OPEN_REPARSE_POINT, and handle-relative rename/disposition operations. Both backends reject reparse/symlink traversal and avoid path-based fallback. Other targets expose the same class but fail closed.

The existing File Web facade remains for compatibility and is marked deprecated because it accepts ambient paths. RootedFs.open(path) returns a pinned RootedFile handle with stat-like size, bounded readRange, streaming, and explicit close operations. It is not made safe by RootedFs; callers must migrate explicitly. The unrestricted File API remains a known compatibility/security limitation until a breaking release can remove or change it.

Hard links are ordinary directory entries and are not distinguishable from files created under the root. The capability prevents path traversal and symlink escapes; it does not prevent an actor with write access to the root filesystem from placing hard links or other content there.

## LazyFile integration

Use createIo with a RootedFs instance to bind file: URIs to the granted root:

```ts
import { createIo, RootedFs } from "@alloy-ts/net";
import { pathToFileURL } from "node:url";

const io = createIo({ file: new RootedFs("/srv/app-data"), maxBytes: 16 * 1024 * 1024 });
const file = io.file(pathToFileURL("/srv/app-data/uploads/avatar.bin"));
const metadata = await file.stat();
const preview = await file.slice(0, 1024).arrayBuffer();
await io.close();
```

The adapter maps the absolute file URI to a relative path under the configured root, opens the file lazily once, and retains that opened handle for range reads. Nested slices compose as half-open ranges. Streams read bounded 64 KiB chunks with backpressure; explicit arrayBuffer/text buffering is limited by maxBytes. The compatibility RootedFs.read(path) buffer method is separately capped at 16 MiB. Io.close prevents further opens and closes opened RootedFile handles. This initial adapter supports only file: URIs; HTTPS and Git HTTPS remain separate capabilities and are not inferred from URI parsing.
