import { afterEach, beforeEach, describe, expect, test } from "vite-plus/test";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { RootedFs } from "./main.ts";
import { createIo } from "./lazy-file.ts";

let dir: string;
beforeEach(async () => {
  dir = await mkdtemp(join(tmpdir(), "alloy-lazy-file-"));
});
afterEach(async () => {
  await rm(dir, { recursive: true, force: true });
});

describe("RootedFs-backed LazyFile", () => {
  test("opens lazily, pins a file handle, and composes nested byte ranges", async () => {
    await writeFile(join(dir, "payload.txt"), "abcdefghij");
    const rooted = new RootedFs(dir);
    const io = createIo({ file: rooted, maxBytes: 32 });
    const file = io.file(pathToFileURL(join(dir, "payload.txt")));
    expect(file.size).toBeUndefined();
    expect((await file.stat()).size).toBe(10);
    expect(file.size).toBe(10);
    expect(await file.text()).toBe("abcdefghij");
    expect(await file.slice(2, 8).slice(1, 3).text()).toBe("de");
    expect(await new Response(file.slice(3, 6).stream()).text()).toBe("def");
    await io.close();
    await expect(file.text()).rejects.toThrow(/Io is closed/);
    await expect(
      Promise.resolve().then(() => io.file(pathToFileURL(join(dir, "payload.txt")))),
    ).rejects.toThrow(/Io is closed/);
  });

  test("rejects file URIs outside the granted root and non-file schemes", async () => {
    const rooted = new RootedFs(dir);
    const io = createIo({ file: rooted });
    const outside = await mkdtemp(join(tmpdir(), "alloy-lazy-outside-"));
    try {
      await writeFile(join(outside, "secret.txt"), "secret");
      expect(() => io.file(pathToFileURL(join(outside, "secret.txt")))).toThrow(
        /outside the granted/,
      );
      expect(() => io.file("https://example.com/data")).toThrow(
        /has only a rooted file capability/,
      );
    } finally {
      await rm(outside, { recursive: true, force: true });
      await io.close();
    }
  });

  test("enforces maxBytes only for explicit buffering", async () => {
    await writeFile(join(dir, "large.txt"), "0123456789");
    const io = createIo({ file: new RootedFs(dir), maxBytes: 4 });
    const file = io.file(pathToFileURL(join(dir, "large.txt")));
    await expect(file.arrayBuffer()).rejects.toThrow(/maxBytes/);
    expect(await new Response(file.stream()).text()).toBe("0123456789");
    await io.close();
  });

  test("opened handle continues to refer to the originally opened file after replacement", async () => {
    await writeFile(join(dir, "data.txt"), "original");
    const rooted = new RootedFs(dir);
    const io = createIo({ file: rooted });
    const file = io.file(pathToFileURL(join(dir, "data.txt")));
    expect((await file.stat()).size).toBe(8);
    await writeFile(join(dir, "replacement.txt"), "new-value");
    await rm(join(dir, "data.txt"));
    await writeFile(join(dir, "data.txt"), "replacement");
    expect(await file.text()).toBe("original");
    expect(await readFile(join(dir, "data.txt"), "utf8")).toBe("replacement");
    await io.close();
  });
});
