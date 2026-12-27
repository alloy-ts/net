import { afterEach, beforeEach, describe, expect, test } from "vite-plus/test";
import { mkdir, mkdtemp, readFile, rm, symlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { File, Blob, Response, RootedFs } from "../main.ts";
let dir: string;
beforeEach(async () => {
  dir = await mkdtemp(join(tmpdir(), "alloy-file-"));
});
afterEach(async () => {
  await rm(dir, { recursive: true, force: true });
});

describe("lazy File and Web Blob", () => {
  test("nonexistent paths, RequestOpts MIME, typed-array writes and metadata", async () => {
    const file = new File(join(dir, "output.txt"));
    expect(file).toBeInstanceOf(globalThis.File);
    expect(file).toBeInstanceOf(Blob);
    expect(file.size).toBe(0);
    expect(file.type).toBe("text/plain;charset=utf-8");
    expect(await file.exists()).toBe(false);
    expect(await file.write(new TextEncoder().encode("datadatadata"))).toBe(12);
    expect(file.name).toBe("output.txt");
    expect(file.lastModified).toBeGreaterThan(0);
    expect(await file.text()).toBe("datadatadata");
    expect(await new Response(file).text()).toBe("datadatadata");
    expect(await file.exists()).toBe(true);
    expect(await file.arrayBuffer()).toBeInstanceOf(ArrayBuffer);
    expect(await file.bytes()).toBeInstanceOf(Uint8Array);
    expect(
      new File(join(dir, "output.txt"), {
        headers: new Headers({ "Content-Type": "application/json" }),
      }).type,
    ).toBe("application/json");
    await file.write('{"ok":true}');
    expect(await file.json()).toEqual({ ok: true });
    file.delete();
    expect(await file.exists()).toBe(false);
  });
  test("file URLs decode spaces, percent signs and unicode; invalid schemes reject", async () => {
    const path = join(dir, "a space % café.txt");
    const url = pathToFileURL(path);
    const file = new File(url);
    await file.write("url");
    expect(await new File(url.href).text()).toBe("url");
    expect(() => new File(new URL("https://example.com/file"))).toThrow();
  });
  test("incremental readable file stream, slice, and recursive deletion", async () => {
    const file = new File(join(dir, "nested", "large.bin"));
    const data = new Uint8Array(200_000).fill(42);
    await file.write(data);
    const reader = file.stream().getReader();
    let bytes = 0,
      chunks = 0;
    while (true) {
      const item = await reader.read();
      if (item.done) break;
      bytes += item.value.length;
      chunks++;
    }
    expect(bytes).toBe(data.length);
    expect(chunks).toBeGreaterThan(1);
    expect(await file.slice(-3).bytes()).toEqual(new Uint8Array([42, 42, 42]));
    new File(join(dir, "nested")).delete({ recursive: true });
    expect(await file.exists()).toBe(false);
  });
  test("Blob parts, slice defaults, streams and ArrayBuffer", async () => {
    const blob = new Blob(["hello", new Uint8Array([33])], { type: "TEXT/PLAIN" });
    expect(blob.type).toBe("text/plain");
    expect(blob.size).toBe(6);
    expect(blob.slice(0, 2).type).toBe("");
    expect(await blob.slice(-1).text()).toBe("!");
    expect(await blob.arrayBuffer()).toBeInstanceOf(ArrayBuffer);
    expect(await new globalThis.Response(blob.stream()).text()).toBe("hello!");
  });
});

test("native File and Blob return real Web streams", async () => {
  const native = await import("../../dist/index.js");
  const path = join(dir, "native.bin");
  const file = new native.net.File(path);
  await file.write("native stream");
  expect(await new globalThis.Response(file.stream()).text()).toBe("native stream");
  const blob = new native.net.Blob(["native blob"]);
  expect(await new globalThis.Response(blob.stream()).text()).toBe("native blob");
});


describe("RootedFs capability", () => {
  test("keeps reads, atomic writes, and deletes beneath the granted directory", async () => {
    const rootPath = join(dir, "root");
    const outsidePath = join(dir, "outside");
    await mkdir(rootPath);
    await mkdir(outsidePath);
    await mkdir(join(rootPath, "nested"));
    await writeFile(join(outsidePath, "secret.txt"), "secret");

    const rooted = new RootedFs(rootPath);
    await rooted.write("nested/data.txt", "inside");
    expect(new TextDecoder().decode(await rooted.read("nested/data.txt"))).toBe("inside");
    expect(await rooted.size("nested/data.txt")).toBe(6);
    expect(await rooted.exists("nested/data.txt")).toBe(true);
    expect(await rooted.exists("nested/missing.txt")).toBe(false);
    expect(await new Response(rooted.stream("nested/data.txt")).text()).toBe("inside");

    await expect(rooted.read("../outside/secret.txt")).rejects.toThrow();
    await expect(rooted.read("/etc/passwd")).rejects.toThrow();
    await expect(rooted.read("nested/../data.txt")).rejects.toThrow();

    await symlink(join(outsidePath, "secret.txt"), join(rootPath, "leaf-link"));
    await symlink(outsidePath, join(rootPath, "parent-link"), "dir");
    await expect(rooted.read("leaf-link")).rejects.toThrow();
    await expect(rooted.read("parent-link/secret.txt")).rejects.toThrow();
    await expect(rooted.write("parent-link/overwrite.txt", "bad")).rejects.toThrow();
    expect(await readFile(join(outsidePath, "secret.txt"), "utf8")).toBe("secret");

    await symlink(join(outsidePath, "secret.txt"), join(rootPath, "replace-link"));
    await rooted.write("replace-link", "safe");
    expect(await readFile(join(outsidePath, "secret.txt"), "utf8")).toBe("secret");
    expect(await readFile(join(rootPath, "replace-link"), "utf8")).toBe("safe");

    await symlink(join(outsidePath, "secret.txt"), join(rootPath, "delete-link"));
    await rooted.delete("delete-link");
    expect(await readFile(join(outsidePath, "secret.txt"), "utf8")).toBe("secret");
  });

  test("bounds whole-file reads while allowing complete large-file streaming", async () => {
    const rootPath = join(dir, "large-root");
    await mkdir(rootPath);
    const rooted = new RootedFs(rootPath);
    const size = 16 * 1024 * 1024 + 1;
    await writeFile(join(rootPath, "large.bin"), new Uint8Array(size));

    await expect(rooted.read("large.bin")).rejects.toThrow(/16 MiB/);

    const reader = rooted.stream("large.bin").getReader();
    let streamed = 0;
    while (true) {
      const chunk = await reader.read();
      if (chunk.done) break;
      streamed += chunk.value.byteLength;
    }
    expect(streamed).toBe(size);
  });

  test("rejects symlinked root entries and does not recursively delete directories", async () => {
    const rootPath = join(dir, "root");
    const outsidePath = join(dir, "outside");
    await mkdir(rootPath);
    await mkdir(outsidePath);
    await writeFile(join(rootPath, "file.txt"), "x");
    expect(() => new RootedFs(".")).toThrow();
    const rooted = new RootedFs(rootPath);
    await mkdir(join(rootPath, "directory"));
    await writeFile(join(rootPath, "directory", "kept.txt"), "kept");
    await expect(rooted.delete("directory")).rejects.toThrow();
    expect(await readFile(join(rootPath, "directory", "kept.txt"), "utf8")).toBe("kept");
    await expect(rooted.delete("")).rejects.toThrow();
    await expect(rooted.delete("..")).rejects.toThrow();
    await expect(rooted.delete("nested/")).rejects.toThrow();
    await expect(rooted.delete("file.txt/child")).rejects.toThrow();
  });
});
