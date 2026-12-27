# Rooted filesystem capability

Status: **implemented on Unix targets; Windows fails closed**.

## API

Construct new RootedFs(rootPath) with an absolute directory path to explicitly grant access to one directory. The root is opened once and retained as a directory handle. Subsequent operations accept only relative paths:

- read(path) — read a regular file.
- write(path, data) — atomically replace a file; parent directories must exist; new files use mode 0600.
- exists(path) and size(path) — inspect regular files.
- stream(path) — stream in bounded 64 KiB chunks.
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

The descriptor-relative implementation is currently available on Unix targets. Other targets expose the same class but its constructor and methods fail closed with an unsupported-platform error; no path-based fallback is used.

The existing File Web facade remains for compatibility and is marked deprecated because it accepts ambient paths. It is not made safe by RootedFs; callers must migrate explicitly. The unrestricted File API remains a known compatibility/security limitation until a breaking release can remove or change it.

Hard links are ordinary directory entries and are not distinguishable from files created under the root. The capability prevents path traversal and symlink escapes; it does not prevent an actor with write access to the root filesystem from placing hard links or other content there.