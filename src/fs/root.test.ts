import { afterEach, beforeEach, describe, expect, test } from "vite-plus/test";
import { mkdir, mkdtemp, readFile, rm, symlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { FileRoot, RootedFileCapability, createIo } from "../main.ts";
import { pathToFileURL } from "node:url";

let dir: string;
beforeEach(async () => {
  dir = await mkdtemp(join(tmpdir(), "alloy-file-root-"));
});
afterEach(async () => {
  await rm(dir, { recursive: true, force: true });
});

describe("FileRoot capability", () => {
  test("reads, writes, checks metadata, streams and removes files relative to the root", async () => {
    const root = new FileRoot(dir);
    await root.createDirAll("nested/child");
    expect(await root.write("nested/child/data.bin", new Uint8Array([1, 2, 3]))).toBe(3);
    expect([...new Uint8Array(await root.read("nested/child/data.bin"))]).toEqual([1, 2, 3]);
    expect(await root.exists("nested/child/data.bin")).toBe(true);
    expect(await root.size("nested/child/data.bin")).toBe(3);
    expect(await root.exists("nested/missing.bin")).toBe(false);
    expect(await new Response(root.stream("nested/child/data.bin")).arrayBuffer()).toEqual(
      new Uint8Array([1, 2, 3]).buffer,
    );
    await root.removeFile("nested/child/data.bin");
    await expect(root.read("nested/child/data.bin")).rejects.toThrow();
    expect(await root.exists("nested/child/data.bin")).toBe(false);
  });

  test("rejects absolute paths and traversal before filesystem access", async () => {
    const root = new FileRoot(dir);
    await expect(root.read("../outside")).rejects.toThrow();
    await expect(root.read(join(dir, "absolute"))).rejects.toThrow();
    await expect(root.write("nested/../../outside", "no")).rejects.toThrow();
  });

  if (process.platform !== "win32") {
    test("atomically replaces and unlinks symlink entries without touching targets", async () => {
      const rootPath = join(dir, "root");
      const outsidePath = join(dir, "outside");
      await mkdir(rootPath);
      await mkdir(outsidePath);
      await writeFile(join(outsidePath, "secret.txt"), "secret");
      const root = new FileRoot(rootPath);

      await symlink(join(outsidePath, "secret.txt"), join(rootPath, "replace-link"));
      await root.write("replace-link", "safe");
      expect(await readFile(join(outsidePath, "secret.txt"), "utf8")).toBe("secret");
      expect(await readFile(join(rootPath, "replace-link"), "utf8")).toBe("safe");

      await symlink(join(outsidePath, "secret.txt"), join(rootPath, "delete-link"));
      await root.removeFile("delete-link");
      expect(await readFile(join(outsidePath, "secret.txt"), "utf8")).toBe("secret");
      await expect(root.read("delete-link")).rejects.toThrow();
    });
  }

  test("opens lazily and keeps a pinned file handle across atomic path replacement", async () => {
    const root = new FileRoot(dir);
    await root.write("source.bin", "original-content");
    const io = createIo({ file: new RootedFileCapability(root) });
    const file = io.file(pathToFileURL(join(dir, "source.bin")));
    expect(file.size).toBeUndefined();

    const stat = await file.stat();
    expect(stat.size).toBe("original-content".length);
    expect(file.size).toBe("original-content".length);

    const nested = file.slice(2, 12).slice(1, 5);
    await root.write("source.bin", "replacement");
    expect(await nested.text()).toBe("gina");
    await io.close();
    await expect(file.text()).rejects.toThrow(/closed/);
  });

  test("rejects file URIs outside the configured root", async () => {
    const root = new FileRoot(dir);
    const io = createIo({ file: new RootedFileCapability(root) });
    const outside = pathToFileURL(join(tmpdir(), "outside-root-file"));
    const lazy = io.file(outside);
    await expect(lazy.stat()).rejects.toThrow(/outside the configured FileRoot/);
    await io.close();
  });

  test("enforces maxBytes for explicit buffering while allowing streaming", async () => {
    const root = new FileRoot(dir);
    await root.write("large.bin", new Uint8Array(32));
    const io = createIo({ file: new RootedFileCapability(root), maxBytes: 16 });
    const lazy = io.file(pathToFileURL(join(dir, "large.bin")));
    expect((await new Response(lazy.stream()).arrayBuffer()).byteLength).toBe(32);
    await expect(lazy.arrayBuffer()).rejects.toThrow(/maxBytes/);
    await io.close();
  });
});
