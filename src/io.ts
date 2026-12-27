/**
 * Lazy Blob-like handles over explicitly granted source capabilities.
 *
 * The local adapter keeps one native file handle open, so path replacement
 * after the first stat/read cannot retarget later range reads.
 */
import { fileURLToPath } from "node:url";
import { isAbsolute, relative, sep } from "node:path";
import { net } from "../dist/index.js";
import {
  parseSourceUri,
  resolveSliceSteps,
  type ParsedSourceUri,
  type SliceStep,
} from "./source-uri.ts";

export type FileUri = string | URL;

export interface FileStat {
  readonly size: number;
  readonly type?: string;
  readonly lastModified?: number;
  readonly rangeReadable: boolean;
  readonly validator?: string;
}
export interface ByteRange { readonly start: number; readonly end: number }
export interface BlobSource {
  stat(signal?: AbortSignal): Promise<FileStat>;
  slice(range: ByteRange, options?: { signal?: AbortSignal }): ReadableStream<Uint8Array>;
  stream(options?: { signal?: AbortSignal }): ReadableStream<Uint8Array>;
  close(): Promise<void>;
}
export interface FileCapability { open(uri: URL, options?: { signal?: AbortSignal }): Promise<BlobSource> }
export interface HttpsCapability { open(uri: URL, options?: { signal?: AbortSignal; headers?: HeadersInit }): Promise<BlobSource> }
export interface GitHttpsCapability { open(uri: Extract<ParsedSourceUri, { scheme: "git+https" }>, options?: { signal?: AbortSignal }): Promise<BlobSource> }
export interface IoOptions {
  readonly file?: FileCapability;
  readonly https?: HttpsCapability;
  readonly gitHttps?: GitHttpsCapability;
  readonly maxBytes?: number;
}
export interface LazyBlob {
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
  readonly lastModified: number | undefined;
  stat(options?: { signal?: AbortSignal }): Promise<FileStat>;
}
export interface Io {
  file(uri: FileUri, hints?: { name?: string; type?: string; lastModified?: number }): LazyFile;
  close(): Promise<void>;
}

type NativeFileRoot = InstanceType<typeof net.FileRoot>;
type NativeFileSource = InstanceType<typeof net.FileRootSource>;

function aborted(signal?: AbortSignal): Error | undefined {
  if (!signal?.aborted) return undefined;
  return signal.reason instanceof Error ? signal.reason : new DOMException("The operation was aborted", "AbortError");
}
function withAbort(stream: ReadableStream<Uint8Array>, signal?: AbortSignal): ReadableStream<Uint8Array> {
  if (!signal) return stream;
  const reader = stream.getReader();
  return new ReadableStream<Uint8Array>({
    async pull(controller) {
      const error = aborted(signal);
      if (error) { await reader.cancel(error); controller.error(error); return; }
      try {
        const item = await reader.read();
        if (item.done) controller.close();
        else controller.enqueue(item.value);
      } catch (error) { controller.error(error); }
    },
    async cancel(reason) { await reader.cancel(reason); },
  });
}

class RootedFileSource implements BlobSource {
  #closed = false;
  constructor(private readonly native: NativeFileSource) {}
  async stat(signal?: AbortSignal): Promise<FileStat> {
    const error = aborted(signal);
    if (error) throw error;
    if (this.#closed) throw new Error("BlobSource is closed");
    const stat = this.native.stat();
    return Object.freeze({
      size: stat.size,
      lastModified: stat.lastModified ?? undefined,
      rangeReadable: true,
      validator: stat.lastModified === undefined ? String(stat.size) : `${stat.size}:${stat.lastModified}`,
    });
  }
  slice(range: ByteRange, options?: { signal?: AbortSignal }): ReadableStream<Uint8Array> {
    if (this.#closed) throw new Error("BlobSource is closed");
    if (!Number.isSafeInteger(range.start) || !Number.isSafeInteger(range.end)
      || range.start < 0 || range.end < range.start) throw new RangeError("invalid byte range");
    return withAbort(this.native.stream(range.start, range.end), options?.signal);
  }
  stream(options?: { signal?: AbortSignal }): ReadableStream<Uint8Array> {
    const stat = this.native.stat();
    return this.slice({ start: 0, end: stat.size }, options);
  }
  async close(): Promise<void> {
    if (this.#closed) return;
    this.#closed = true;
    this.native.close();
  }
}

/** Adapt an explicitly rooted native FileRoot into the file URI capability. */
export class RootedFileCapability implements FileCapability {
  constructor(private readonly root: NativeFileRoot) {}
  async open(uri: URL, options?: { signal?: AbortSignal }): Promise<BlobSource> {
    const error = aborted(options?.signal);
    if (error) throw error;
    const target = fileURLToPath(uri);
    const rel = relative(this.root.rootPath, target);
    if (!rel || rel === "." || isAbsolute(rel) || rel === ".." || rel.startsWith(`..${sep}`)) {
      throw new Error("file URI is outside the configured FileRoot capability");
    }
    const relativePath = rel.split(sep).join("/");
    const native = await this.root.openSource(relativePath);
    return new RootedFileSource(native);
  }
}

interface LazyState {
  source?: Promise<BlobSource>;
  stat?: FileStat;
  closed: boolean;
}
class LazyBlobView implements LazyBlob {
  constructor(
    protected readonly state: LazyState,
    protected readonly getSource: () => Promise<BlobSource>,
    protected readonly steps: readonly SliceStep[],
    protected readonly maxBytes: number,
    readonly type: string,
  ) {}
  get size(): number | undefined {
    if (this.state.stat) return resolveSliceSteps(this.state.stat.size, this.steps).end
      - resolveSliceSteps(this.state.stat.size, this.steps).start;
    return undefined;
  }
  slice(start?: number, end?: number, contentType?: string): LazyBlob {
    return new LazyBlobView(this.state, this.getSource, [...this.steps, { start, end }],
      this.maxBytes, contentType ?? "");
  }
  protected async resolvedSource(signal?: AbortSignal): Promise<{ source: BlobSource; range: ByteRange }> {
    const error = aborted(signal);
    if (error) throw error;
    const source = await this.getSource();
    const stat = this.state.stat ?? await source.stat(signal);
    this.state.stat = stat;
    const range = resolveSliceSteps(stat.size, this.steps);
    return { source, range };
  }
  stream(options?: { signal?: AbortSignal }): ReadableStream<Uint8Array> {
    let reader: ReadableStreamDefaultReader<Uint8Array> | undefined;
    const view = this;
    return new ReadableStream<Uint8Array>({
      async pull(controller) {
        try {
          if (!reader) {
            const { source, range } = await view.resolvedSource(options?.signal);
            reader = source.slice(range, options).getReader();
          }
          const result = await reader.read();
          if (result.done) controller.close();
          else controller.enqueue(result.value);
        } catch (error) { controller.error(error); }
      },
      async cancel(reason) { await reader?.cancel(reason); },
    });
  }
  async arrayBuffer(options?: { signal?: AbortSignal }): Promise<ArrayBuffer> {
    const { range } = await this.resolvedSource(options?.signal);
    const length = range.end - range.start;
    if (length > this.maxBytes) throw new RangeError("source exceeds configured maxBytes");
    const chunks: Uint8Array[] = [];
    let total = 0;
    const reader = this.stream(options).getReader();
    try {
      while (true) {
        const item = await reader.read();
        if (item.done) break;
        total += item.value.byteLength;
        if (total > this.maxBytes) throw new RangeError("source exceeds configured maxBytes");
        chunks.push(item.value);
      }
    } catch (error) {
      await reader.cancel(error);
      throw error;
    }
    const output = new Uint8Array(total);
    let offset = 0;
    for (const chunk of chunks) { output.set(chunk, offset); offset += chunk.byteLength; }
    return output.buffer;
  }
  async text(options?: { signal?: AbortSignal }): Promise<string> {
    return new TextDecoder().decode(await this.arrayBuffer(options));
  }
}

class LazyFileHandle extends LazyBlobView implements LazyFile {
  readonly name: string;
  constructor(
    readonly uri: string,
    private readonly parsed: ParsedSourceUri,
    private readonly hints: { name?: string; type?: string; lastModified?: number },
    state: LazyState,
    getSource: () => Promise<BlobSource>,
    maxBytes: number,
  ) {
    super(state, getSource, [], maxBytes, hints.type ?? "");
    const rawName = parsed.scheme === "https"
      ? parsed.url.pathname.split("/").pop() ?? ""
      : parsed.path.split("/").pop() ?? "";
    this.name = hints.name ?? (parsed.scheme === "https" ? decodeURIComponent(rawName) : rawName);
  }
  get lastModified(): number | undefined { return this.state.stat?.lastModified ?? this.hints.lastModified; }
  async stat(options?: { signal?: AbortSignal }): Promise<FileStat> {
    const error = aborted(options?.signal);
    if (error) throw error;
    const source = await this.getSource();
    const stat = this.state.stat ?? await source.stat(options?.signal);
    this.state.stat = stat;
    return stat;
  }
}

/** Construct lazy source handles. Opening occurs only on stat/read/stream. */
export function createIo(options: IoOptions = {}): Io {
  const maxBytes = options.maxBytes ?? 64 * 1024 * 1024;
  if (!Number.isSafeInteger(maxBytes) || maxBytes < 0) throw new RangeError("maxBytes must be a non-negative safe integer");
  let closed = false;
  const sources = new Set<BlobSource>();
  const io: Io = {
    file(uri, hints = {}) {
      if (closed) throw new Error("Io is closed");
      const parsed = parseSourceUri(uri);
      const state: LazyState = { closed: false };
      const getSource = async (): Promise<BlobSource> => {
        if (closed || state.closed) throw new Error("Io is closed");
        if (!state.source) {
          state.source = (async () => {
            let source: BlobSource;
            if (parsed.scheme === "file") {
              if (!options.file) throw new Error("file capability was not granted");
              source = await options.file.open(parsed.url);
            } else if (parsed.scheme === "https") {
              if (!options.https) throw new Error("HTTPS capability was not granted");
              source = await options.https.open(parsed.url);
            } else {
              if (!options.gitHttps) throw new Error("Git HTTPS capability was not granted");
              source = await options.gitHttps.open(parsed);
            }
            if (closed || state.closed) { await source.close(); throw new Error("Io is closed"); }
            sources.add(source);
            return source;
          })();
        }
        return state.source!;
      };
      return new LazyFileHandle(typeof uri === "string" ? uri : uri.href, parsed, hints, state, getSource, maxBytes);
    },
    async close() {
      if (closed) return;
      closed = true;
      const opened = await Promise.allSettled([...sources].map(source => source.close()));
      sources.clear();
      const failure = opened.find((result): result is PromiseRejectedResult => result.status === "rejected");
      if (failure) throw failure.reason;
    },
  };
  return io;
}
