# LazyFile and BlobSource design (proposal)

Status: **Provisional design with pure reference functions and an initial rooted local adapter**. The TypeScript and Rust URI/range references are implemented in `src/source-uri.ts` and `src/source_uri.rs`; the rooted local adapter is implemented for Unix and Windows in `src/fs/rooted.rs` and `src/fs/rooted_windows.rs`, with the JS LazyFile views in `src/lazy-file.ts`. HTTPS and Git adapters remain unimplemented.

## Decision

Use a net-owned, lazy, Blob-like abstraction. Do not subclass the platform `Blob` or `File`.

A web `Blob` has synchronous `size` and `type` metadata. A remote or capability-gated source may not know its size until asynchronous I/O. Subclassing `Blob` would therefore promise semantics that cannot be upheld for all supported sources.

Separate responsibilities:

1. `LazyFile` / `LazyBlob`: immutable JS-facing handles and range views.
2. `BlobSource`: asynchronous metadata and byte-source contract.
3. `Io`: owner of source capabilities, resource limits, caches, and adapter lifetimes.
4. Adapters: local filesystem, HTTPS, and Git-over-HTTPS implementations.

## TypeScript public API

```ts
export type FileUri = string | URL;

export interface FileStat {
  /** Exact byte length when known. */
  readonly size: number;
  readonly type?: string;
  /** Unix epoch milliseconds. */
  readonly lastModified?: number;
  readonly rangeReadable: boolean;
  /** Stable validator: e.g. ETag, file identity/version, or Git object id. */
  readonly validator?: string;
}

export interface ByteRange {
  /** Inclusive start byte. */
  readonly start: number;
  /** Exclusive end byte. */
  readonly end: number;
}

export interface BlobSource {
  stat(signal?: AbortSignal): Promise<FileStat>;

  /**
   * Return only [start, end). The stream must fail, not silently return
   * an unrelated/full representation, if the requested range cannot be
   * honored under the source's consistency contract.
   */
  slice(range: ByteRange, options?: { signal?: AbortSignal }): ReadableStream<Uint8Array>;

  /** Lazily stream the complete representation. */
  stream(options?: { signal?: AbortSignal }): ReadableStream<Uint8Array>;

  /** Idempotent. Releases adapter-owned handles/connections. */
  close(): Promise<void>;
}

export interface LazyBlob {
  /** Undefined until metadata has been resolved. */
  readonly size: number | undefined;
  readonly type: string;

  slice(start?: number, end?: number, contentType?: string): LazyBlob;
  stream(options?: { signal?: AbortSignal }): ReadableStream<Uint8Array>;
  arrayBuffer(options?: { signal?: AbortSignal }): Promise<ArrayBuffer>;
  text(options?: { signal?: AbortSignal }): Promise<string>;
}

export interface LazyFile extends LazyBlob {
  readonly uri: string;
  readonly name: string;
  /** Undefined until metadata has been resolved or supplied as a hint. */
  readonly lastModified: number | undefined;

  stat(options?: { signal?: AbortSignal }): Promise<FileStat>;
}

export interface FileCapability {
  open(uri: URL, options?: { signal?: AbortSignal }): Promise<BlobSource>;
}

export interface HttpsCapability {
  open(
    uri: URL,
    options?: {
      signal?: AbortSignal;
      headers?: HeadersInit;
    },
  ): Promise<BlobSource>;
}

export interface GitHttpsCapability {
  open(
    uri: ParsedGitHttpsSource,
    options?: {
      signal?: AbortSignal;
    },
  ): Promise<BlobSource>;
}

export interface IoOptions {
  readonly file?: FileCapability;
  readonly https?: HttpsCapability;
  readonly gitHttps?: GitHttpsCapability;
  readonly maxBytes?: number;
  readonly maxConcurrentReads?: number;
  readonly maxRedirects?: number;
}

export interface Io {
  /** Parses and constructs a lazy handle; must not read resource bytes. */
  file(
    uri: FileUri,
    hints?: {
      name?: string;
      type?: string;
      lastModified?: number;
    },
  ): LazyFile;

  /** Stops new opens and releases Io-owned resources. Idempotent. */
  close(): Promise<void>;
}

export declare function createIo(options: IoOptions): Io;
```

### Semantics

- `io.file(uri)` parses and validates the URI and returns a handle. It does not open the resource or read bytes.
- The first `stat()` or read opens the selected capability. Opening is lazy and may fail asynchronously.
- `size` is a metadata cache/hint, not an operation that triggers I/O. It is `undefined` until known.
- `slice()` creates a range view and performs no I/O. Positive offsets can be represented immediately. Negative offsets follow Blob-style semantics and are resolved against size when metadata is available; a read of such a view may therefore perform `stat()` first.
- `stream()` returns a stream immediately; source opening occurs lazily as the stream is pulled. Errors surface as stream errors, never as clean EOF.
- `arrayBuffer()` is explicitly buffering and must enforce `maxBytes`.
- `close()` on `Io` is idempotent, rejects new opens, and initiates cancellation/cleanup of owned sources. Existing streams terminate according to the adapter's documented close behavior.

A `LazyBlob` is a view over a source plus a normalized range. Nested slices compose offsets; they do not create independent source connections or copy bytes.

## URI grammar and parsing

Expose a pure parser so validation can be tested without filesystem or network access:

```ts
export type ParsedSourceUri =
  | { readonly scheme: "file"; readonly url: URL; readonly path: string }
  | { readonly scheme: "https"; readonly url: URL }
  | ParsedGitHttpsSource;

export interface ParsedGitHttpsSource {
  readonly scheme: "git+https";
  readonly repository: URL;
  readonly ref: string | undefined;
  /** Repository-relative POSIX path, already validated and decoded once. */
  readonly path: string;
}

export type SourceUriErrorCode =
  | "INVALID_URI"
  | "UNSUPPORTED_SCHEME"
  | "INVALID_AUTHORITY"
  | "INVALID_PATH"
  | "INVALID_GIT_URI";

export class SourceUriError extends Error {
  readonly code: SourceUriErrorCode;
}

export function parseSourceUri(input: string | URL): ParsedSourceUri;
```

Initial accepted forms:

- `file:///absolute/path/to/file`
- `https://host/path/to/file`
- `git+https://host/owner/repository.git#ref=main&path=assets/file.bin`

For Git URIs, the fragment is local addressing metadata and is not sent in the HTTP request. Require exactly one `path`; permit at most one `ref`. Reject duplicate/unknown fragment keys in v1. Resolve the requested ref once and pin the resulting immutable commit before reading the tree entry. A moving branch name must never identify different bytes between `stat()` and `slice()`.

Parser/security requirements:

- Accept only the three schemes above in v1; unsupported schemes fail closed.
- Require HTTPS for network sources. Reject embedded username/password.
- For `file:`, require an absolute local path; reject remote authorities by default.
- Reject malformed percent escapes, NUL, traversal components, and ambiguous duplicate parameters.
- Validate encoded path separators before decoding. In particular, do not decode `%2F` and then treat it as an ordinary separator without applying traversal checks to the resulting path.
- Decode path components exactly once.
- URI scheme selects a capability; it never grants that capability.
- Redirect targets must be re-authorized by the HTTPS capability. Do not silently downgrade HTTPS or cross a capability boundary.

## Pure reference implementation

`parseSourceUri` / `parse_source_uri` validate the supported URI forms without opening resources or granting access. `resolveSliceSteps` / `resolve_slice_steps` compose nested half-open Blob-style ranges after the source size is known. The TypeScript and Rust modules include adversarial acceptance/rejection vectors; adapters must still enforce their own capability, redirect, identity, and resource policies.

## Rust core contract

Keep the source contract independent of N-API and JavaScript so native server and Worker adapters can use it. The aliases below are illustrative and should map to the project's selected async runtime.

```rust
use std::{pin::Pin, sync::Arc};
use bytes::Bytes;
use futures_core::Stream;

pub type BoxByteStream =
    Pin<Box<dyn Stream<Item = Result<Bytes, FileError>> + Send + 'static>>;
pub type SharedBlobSource = Arc<dyn BlobSource>;
pub type FileFuture<T> =
    Pin<Box<dyn std::future::Future<Output = T> + Send + 'static>>;

#[derive(Debug, Clone)]
pub struct FileStat {
    pub size: u64,
    pub content_type: Option<String>,
    pub last_modified_ms: Option<i64>,
    pub range_readable: bool,
    pub validator: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    pub start: u64,
    pub end: u64, // exclusive
}

impl ByteRange {
    pub fn new(start: u64, end: u64) -> Result<Self, FileError> {
        if end < start {
            return Err(FileError::InvalidRange);
        }
        Ok(Self { start, end })
    }

    pub fn len(self) -> u64 { self.end - self.start }
    pub fn is_empty(self) -> bool { self.start == self.end }
}

pub trait BlobSource: Send + Sync + 'static {
    fn stat(&self, cancel: CancellationToken)
        -> FileFuture<Result<FileStat, FileError>>;

    fn slice(&self, range: ByteRange, cancel: CancellationToken)
        -> FileFuture<Result<BoxByteStream, FileError>>;

    fn stream(&self, cancel: CancellationToken)
        -> FileFuture<Result<BoxByteStream, FileError>>;

    fn close(&self) -> FileFuture<Result<(), FileError>>;
}

pub type SharedFileCapability = Arc<dyn FileCapability>;

pub trait FileCapability: Send + Sync + 'static {
    fn open(&self, uri: ParsedSourceUri, cancel: CancellationToken)
        -> FileFuture<Result<SharedBlobSource, FileError>>;
}

#[derive(Debug, thiserror::Error)]
pub enum FileError {
    #[error("invalid URI")] InvalidUri,
    #[error("unsupported URI scheme")] UnsupportedScheme,
    #[error("permission denied")] PermissionDenied,
    #[error("resource not found")] NotFound,
    #[error("invalid byte range")] InvalidRange,
    #[error("range reads unsupported")] RangeNotSupported,
    #[error("resource changed during read")] ResourceChanged,
    #[error("resource exceeds configured limit")] TooLarge,
    #[error("operation cancelled")] Cancelled,
    #[error("I/O error: {0}")] Io(String),
}
```

`CancellationToken` and `ParsedSourceUri` are project-level types to define. The important contract is that cancellation is explicit and source errors remain distinguishable from EOF.

### Lazy handles and range views

The Rust-facing wrapper can keep source acquisition lazy:

```rust
#[derive(Clone)]
pub struct LazyFile {
    uri: ParsedSourceUri,
    opener: Arc<dyn FileOpener>,
    hints: FileHints,
}

#[derive(Clone)]
pub struct LazyBlob {
    source: Arc<dyn LazySource>,
    range: Option<ByteRange>,
    content_type: Option<String>,
}

pub trait LazySource: Send + Sync + 'static {
    fn stat(&self, cancel: CancellationToken)
        -> FileFuture<Result<FileStat, FileError>>;

    fn read(&self, range: Option<ByteRange>, cancel: CancellationToken)
        -> FileFuture<Result<BoxByteStream, FileError>>;
}
```

For example, `file.slice(100, 500).slice(10, 20)` denotes original bytes `[110, 120)`. Range arithmetic must use checked addition and reject overflow. A requested range outside the source size follows Blob-style clamping after size is known; invalid negative/overflowing numeric inputs are rejected.

## Capability adapters

### Local filesystem

- Require an explicitly granted root/directory capability.
- Resolve and validate paths against that root; account for symlinks and platform path semantics.
- Prefer an opened file handle for subsequent metadata and range reads rather than re-opening a mutable path for every slice.
- Enforce per-file and aggregate read limits.
- Do not infer access from the `file:` scheme.

`RootedFs` is implemented on Unix and Windows. Unix uses pinned directory descriptors with openat/renameat/unlinkat; Windows uses NtCreateFile relative to pinned directory handles with OBJ_DONT_REPARSE and FILE_OPEN_REPARSE_POINT, plus handle-relative rename/disposition. RootedFs.open() returns a pinned RootedFile handle for metadata, bounded range reads, streaming, and close. `createIo({ file: rootedFs })` maps file: URIs under the granted root and creates lazy range views backed by that handle. Other platforms fail closed. HTTPS and Git adapters remain unimplemented. The local adapter's current consistency guarantee is handle identity after open; in-place writes to the same inode may still be observed by later range reads.

### HTTPS

- Use an injected HTTP client and explicit host/redirect policy.
- Use `HEAD` only as an optimization; support a bounded metadata fallback when servers do not implement it correctly.
- Use byte-range requests where available.
- Verify status and `Content-Range`; never treat a server's ignored Range request as a successful slice.
- Pin validators (ETag or equivalent) across metadata and reads. If the entity changes, fail with `ResourceChanged`.
- Enforce redirect count, response size, timeouts, and cancellation.

### Git HTTPS

- Resolve repository/ref through an injected Git transport.
- Pin the resolved commit id for the opened source's lifetime.
- Resolve the repository-relative path against that commit's tree.
- Use object metadata for size and object content for reads.
- Never execute hooks or repository-provided code.
- Enforce repository, object-size, and transfer limits.

Adapters must not silently fall back across schemes. A failed local open does not become an HTTPS request; a failed Git lookup does not become a generic URL fetch.

## Consistency, cancellation, and ownership

- The source must provide a stable representation across `stat()` and later reads, or detect a change and return `ResourceChanged`.
- Git achieves this by commit pinning. HTTPS uses validators and conditional range reads. Local sources should retain a stable file handle where supported and document in-place mutation limitations.
- Cancelling one stream cancels that stream's read. It must not cancel unrelated views unless the adapter shares a non-separable transport; such sharing must be explicit.
- Dropping a JS wrapper must not require synchronous asynchronous cleanup. The `Io` owner tracks and closes adapter resources.
- `Io.close()` prevents new opens and cancels/cleans owned resources. It is idempotent.
- Backpressure must propagate to the underlying source. Adapters must not buffer an unbounded response.
- Stream read failure is an error, not EOF.

## Decisions, costs, and reversibility

| Decision     | Alternative                   | Recommendation                       | Cost / reversibility                                                                                 |
| ------------ | ----------------------------- | ------------------------------------ | ---------------------------------------------------------------------------------------------------- |
| Public type  | Native `Blob`/`File` subclass | Net-owned Blob-like type             | Requires explicit conversion for APIs demanding native Blob; public type change later is disruptive. |
| Open timing  | Open in `io.file()`           | Lazy on first stat/read              | More state/error paths; prevents construction from causing I/O.                                      |
| Git identity | Floating branch/tag           | Pin immutable commit                 | One ref-resolution step; reverting to floating identity weakens consistency.                         |
| Authority    | Scheme grants access          | Injected capability                  | More setup; preserves least privilege and testability.                                               |
| Ranges       | Buffer whole source           | Native range reads                   | Adapter complexity; essential for large/remote objects.                                              |
| Metadata     | Synchronous size only         | Async `stat()`, optional cached hint | Async call-site cost; supports all source schemes honestly.                                          |
| Cache        | Implicit global cache         | Bounded `Io`-owned cache             | Requires eviction/validator policy; can evolve without public API changes.                           |

## Acceptance fixtures

A conforming adapter should pass the same fixture suite:

1. URI parser accepts each canonical scheme and rejects unsupported schemes, malformed escapes, duplicate Git keys, credentials, remote file authorities, traversal, NUL, and encoded separator traversal.
2. `io.file()` performs no source open; first `stat()` opens exactly once.
3. Empty file reports size zero and streams zero bytes.
4. Nested slices compose correctly, including empty and clamped ranges.
5. Out-of-range and overflow ranges never wrap or return unrelated bytes.
6. Range-unsupported HTTPS fails clearly or uses only an explicitly configured bounded fallback.
7. Ignored/malformed HTTP Range responses fail; they do not return the full entity as the slice.
8. Source mutation between stat and slice is detected or excluded by a pinned immutable identity.
9. Cancellation stops reads and releases resources; unrelated streams remain live.
10. Read errors propagate as stream errors, not clean EOF.
11. `arrayBuffer()` respects `maxBytes`; streaming remains backpressured and bounded.
12. Missing capability produces `PermissionDenied`; URI parsing alone never grants access.
13. `Io.close()` is idempotent, prevents new opens, and terminates owned resources.

## Implementation order

1. Pure URI parser and adversarial parser fixtures.
2. In-memory `BlobSource` and range-view arithmetic.
3. Rust `LazyFile`/ `LazyBlob` semantics.
4. Rooted local filesystem capability.
5. HTTPS adapter with validator, range, redirect, and cancellation tests.
6. Git HTTPS adapter with immutable commit pinning.
7. N-API wrapper and JS stream-lifetime conformance.
8. Shared adapter fixtures across native and Worker integrations.

The smallest first implementation is the parser, in-memory source, and range-view implementation. This validates the public semantics before filesystem and network adapters add security and operational complexity.
