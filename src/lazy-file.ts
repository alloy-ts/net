/**
 * Lazy Blob-like views backed by an explicitly granted RootedFs capability.
 * This adapter intentionally supports only file: URIs; it never falls back
 * to ambient filesystem access or to a network adapter.
 */
import { basename, isAbsolute, relative, resolve, sep } from "node:path";
import { fileURLToPath } from "node:url";
import { parseSourceUri, resolveSliceSteps, type SliceStep } from "./source-uri.ts";
import type { RootedFs, RootedFile } from "./main.ts";

export interface FileStat {
  readonly size: number;
  readonly type?: string;
  readonly lastModified?: number;
  readonly rangeReadable: boolean;
}
export interface BlobSource {
  stat(): Promise<FileStat>;
  read(range: { start: number; end: number }): Promise<Uint8Array>;
  size(): Promise<number>;
}
export interface LazyBlobLike {
  readonly size: number | undefined;
  readonly type: string;
  slice(start?: number, end?: number, contentType?: string): LazyBlobLike;
  stream(): ReadableStream<Uint8Array>;
  arrayBuffer(): Promise<ArrayBuffer>;
  text(): Promise<string>;
}
export interface LazyFileLike extends LazyBlobLike {
  readonly uri: string;
  readonly name: string;
  readonly lastModified: number | undefined;
  stat(): Promise<FileStat>;
}
export interface Io {
  file(
    uri: string | URL,
    hints?: { name?: string; type?: string; lastModified?: number },
  ): LazyFileLike;
  close(): Promise<void>;
}
export interface IoOptions {
  readonly file: RootedFs;
  readonly maxBytes?: number;
}

const CHUNK_SIZE = 64 * 1024;
const DEFAULT_MAX_BYTES = 16 * 1024 * 1024;

function relativeFilePath(rootPath: string, fileUrl: URL): string {
  const root = resolve(rootPath);
  const target = resolve(fileURLToPath(fileUrl));
  const child = relative(root, target);
  if (!child || child === ".." || child.startsWith(".." + sep) || isAbsolute(child)) {
    throw new TypeError("file URI is outside the granted RootedFs directory");
  }
  return child.split(sep).join("/");
}

class RootedBlobSource implements BlobSource {
  private handlePromise?: Promise<RootedFile>;
  private cachedStat?: FileStat;
  private closed = false;
  constructor(
    private readonly root: RootedFs,
    readonly path: string,
    private readonly canOpen: () => boolean,
  ) {}
  private handle(): Promise<RootedFile> {
    if (this.closed || !this.canOpen()) return Promise.reject(new Error("Io is closed"));
    this.handlePromise ??= this.root.open(this.path);
    return this.handlePromise;
  }
  async stat(): Promise<FileStat> {
    const handle = await this.handle();
    this.cachedStat ??= Object.freeze({ size: handle.size, rangeReadable: true });
    return this.cachedStat;
  }
  async read(range: { start: number; end: number }): Promise<Uint8Array> {
    const handle = await this.handle();
    return new Uint8Array(await handle.readRange(range.start, range.end));
  }
  async size(): Promise<number> {
    return (await this.stat()).size;
  }
  get cachedSize(): number | undefined {
    return this.cachedStat?.size;
  }
  async close(): Promise<void> {
    this.closed = true;
    if (this.handlePromise) {
      const handle = await this.handlePromise;
      handle.close();
    }
  }
}

export class LazyBlob implements LazyBlobLike {
  constructor(
    protected readonly source: RootedBlobSource,
    protected readonly steps: readonly SliceStep[],
    readonly type: string,
    protected readonly maxBytes: number,
    protected readonly canOpen: () => boolean,
  ) {}
  get size(): number | undefined {
    return undefined;
  }

  slice(start?: number, end?: number, contentType = ""): LazyBlob {
    return new LazyBlob(
      this.source,
      [...this.steps, { start, end }],
      contentType,
      this.maxBytes,
      this.canOpen,
    );
  }

  protected async range(): Promise<{ start: number; end: number }> {
    if (!this.canOpen()) throw new Error("Io is closed");
    const size = await this.source.size();
    return resolveSliceSteps(size, this.steps);
  }

  stream(): ReadableStream<Uint8Array> {
    let range: { start: number; end: number } | undefined;
    let offset = 0;
    let opening: Promise<void> | undefined;
    return new ReadableStream<Uint8Array>({
      pull: async (controller) => {
        try {
          if (!this.canOpen()) throw new Error("Io is closed");
          opening ??= this.range().then((value) => {
            range = value;
            offset = value.start;
          });
          await opening;
          if (!range || offset >= range.end) {
            controller.close();
            return;
          }
          const end = Math.min(range.end, offset + CHUNK_SIZE);
          const bytes = await this.source.read({ start: offset, end });
          if (bytes.byteLength === 0)
            throw new Error("unexpected EOF while reading rooted file range");
          offset += bytes.byteLength;
          controller.enqueue(bytes);
        } catch (error) {
          controller.error(error);
        }
      },
    });
  }

  async arrayBuffer(): Promise<ArrayBuffer> {
    const range = await this.range();
    const length = range.end - range.start;
    if (length > this.maxBytes) throw new RangeError("LazyBlob exceeds configured maxBytes");
    const chunks: Uint8Array[] = [];
    let total = 0;
    const reader = this.stream().getReader();
    try {
      for (;;) {
        const { value, done } = await reader.read();
        if (done) break;
        total += value.byteLength;
        if (total > this.maxBytes) throw new RangeError("LazyBlob exceeds configured maxBytes");
        chunks.push(value);
      }
    } finally {
      reader.releaseLock();
    }
    const joined = new Uint8Array(total);
    let offset = 0;
    for (const chunk of chunks) {
      joined.set(chunk, offset);
      offset += chunk.byteLength;
    }
    return joined.buffer;
  }

  async text(): Promise<string> {
    return new TextDecoder().decode(await this.arrayBuffer());
  }
}

export class LazyFile extends LazyBlob implements LazyFileLike {
  constructor(
    source: RootedBlobSource,
    readonly uri: string,
    readonly name: string,
    typeHint: string,
    readonly lastModified: number | undefined,
    maxBytes: number,
    canOpen: () => boolean,
  ) {
    super(source, [], typeHint, maxBytes, canOpen);
  }
  async stat(): Promise<FileStat> {
    return this.source.stat();
  }
  override get size(): number | undefined {
    return this.source.cachedSize;
  }
}

export function createIo(options: IoOptions): Io {
  const maxBytes = options.maxBytes ?? DEFAULT_MAX_BYTES;
  if (!Number.isSafeInteger(maxBytes) || maxBytes < 0)
    throw new RangeError("maxBytes must be a non-negative safe integer");
  let closed = false;
  const sources = new Set<RootedBlobSource>();
  return Object.freeze({
    file(
      uri: string | URL,
      hints: { name?: string; type?: string; lastModified?: number } = {},
    ): LazyFile {
      if (closed) throw new Error("Io is closed");
      const parsed = parseSourceUri(uri);
      if (parsed.scheme !== "file")
        throw new TypeError("this Io instance has only a rooted file capability");
      const path = relativeFilePath(options.file.rootPath, parsed.url);
      const source = new RootedBlobSource(options.file, path, () => !closed);
      sources.add(source);
      const textUri = typeof uri === "string" ? uri : uri.href;
      return new LazyFile(
        source,
        textUri,
        hints.name ?? basename(fileURLToPath(parsed.url)),
        hints.type ?? "application/octet-stream",
        hints.lastModified,
        maxBytes,
        () => !closed,
      );
    },
    async close(): Promise<void> {
      if (closed) return;
      closed = true;
      await Promise.all([...sources].map((source) => source.close()));
      sources.clear();
    },
  });
}
