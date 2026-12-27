# LazyFile and BlobSource design (proposal)

Status: **Provisional design with pure reference functions**. The TypeScript and Rust URI/range references are implemented in `src/source-uri.ts` and `src/source_uri.rs`; filesystem, HTTPS, and Git adapters remain unimplemented.

## Decision

Do not model an unknown-size source as a platform `Blob`, `File`, or a Blob-conforming subtype. A web `Blob` has synchronous numeric `size`; a remote or capability-gated source may not know its size until asynchronous I/O. A `size: number | undefined` property is not Blob conformance.

Separate responsibilities:

1. `Source` / `BlobSource`: immutable source handle and range views with asynchronous metadata and byte access; it makes no synchronous Blob-size promise.
2. `toBlob()`: explicit asynchronous conversion that resolves metadata, reads the complete representation under `maxBytes`, then constructs and returns a native `Blob`.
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

export interface Source {
  stat(signal?: AbortSignal): Promise<FileStat>;

  /**
   * Return only [start, end). The stream must fail, not silently return
   * an unrelated/full representation, if the requested range cannot be
   * honored under the source's consistency contract.
   */
  slice(
    range: ByteRange,
    options?: { signal?: AbortSignal },
  ): ReadableStream<Uint8Array>;

  /** Lazily stream the complete representation. */
  stream(options?: { signal?: AbortSignal }): ReadableStream<Uint8Array>;

  /** Idempotent. Releases adapter-owned handles/connections. */
  close(): Promise<void>;
}

export interface SourceView {
  slice(start?: number, end?: number): SourceView;
  stream(options?: { signal?: AbortSignal }): ReadableStream<Uint8Array>;
  arrayBuffer(options?: { signal?: AbortSignal; maxBytes?: number }): Promise<ArrayBuffer>;
  text(options?: { signal?: AbortSignal; maxBytes?: number }): Promise<string>;
  /** Materializes the complete view after async size resolution and maxBytes validation. */
  toBlob(options?: { signal?: AbortSignal; maxBytes?: number; type?: string }): Promise<Blob>;
}

export interface LazyFile extends SourceView {
  readonly uri: string;
  readonly name: string;
  stat(options?: { signal?: AbortSignal }): Promise<FileStat>;
}

export interface FileCapability {
  open(uri: URL, options?: { signal?: AbortSignal }): Promise<Source>;
}

export interface HttpsCapability {
  open(uri: URL, options?: {
    signal?: AbortSignal;
    headers?: HeadersInit;
  }): Promise<Source>;
}

export interface GitHttpsCapability {
  open(uri: ParsedGitHttpsSource, options?: {
    signal?: AbortSignal;
  }): Promise<Source>;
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
  file(uri: FileUri, hints?: {
    name?: string;
    type?: string;
    lastModified?: number;
  }): LazyFile;

  /** Stops new opens and releases Io-owned resources. Idempotent. */
  close(): Promise<void>;
}

export declare function createIo(options: IoOptions): Io;
```

### Semantics

- `io.file(uri)` parses and validates the URI and returns a handle. It does not open the resource or read bytes.
- The first `stat()` or read opens the selected capability. Opening is lazy and may fail asynchronously.
- Source metadata is asynchronous: call `stat()` to obtain a numeric size. Do not expose an unknown size as a Blob `size` property. `SourceView.toBlob()` resolves metadata and materializes the complete view under `maxBytes` before returning a native Blob.
- `slice()` creates a range view and performs no I/O. Positive offsets can be represented immediately. Negative offsets follow Blob-style semantics and are resolved against size when metadata is available; a read of such a view may therefore perform `stat()` first.
- `stream()` returns a stream immediately; source opening occurs lazily as the stream is pulled. Errors surface as stream errors, never as clean EOF.
- `arrayBuffer()` is explicitly buffering and must enforce `maxBytes`.
- `close()` on `Io` is idempotent, rejects new opens, and initiates cancellation/cleanup of owned sources. Existing streams terminate according to the adapter's documented close behavior.

A `SourceView` is a view over a source plus a normalized range. Nested slices compose offsets; they do not create independent source connections or copy bytes. Only `toBlob()` creates a platform Blob, after the complete byte length is known and the configured materialization limit has been checked.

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
pub type SharedSource = Arc<dyn Source>;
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

pub trait Source: Send + Sync + 'static {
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
        -> FileFuture<Result<SharedSource, FileError>>;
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
pub struct SourceView {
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
