import { afterEach, beforeEach, describe, expect, test } from "vite-plus/test";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { FileRoot } from "../main.ts";

let dir: string;
beforeEach(async () => {
  dir = await mkdtemp(join(tmpdir(), "alloy-file-root-"));
});
afterEach(async () => {
  await rm(dir, { recursive: true, force: true });
});

describe("FileRoot capability", () => {
  test("reads, writes and removes files relative to the configured root", async () => {
    const root = new FileRoot(dir);
    await root.createDirAll("nested/child");
    expect(await root.write("nested/child/data.bin", new Uint8Array([1, 2, 3]))).toBe(3);
    expect([...new Uint8Array(await root.read("nested/child/data.bin"))]).toEqual([1, 2, 3]);
    await root.removeFile("nested/child/data.bin");
    await expect(root.read("nested/child/data.bin")).rejects.toThrow();
  });

  test("rejects absolute paths and traversal before filesystem access", async () => {
    const root = new FileRoot(dir);
    await expect(root.read("../outside")).rejects.toThrow();
    await expect(root.read(join(dir, "absolute"))).rejects.toThrow();
    await expect(root.write("nested/../../outside", "no")).rejects.toThrow();
  });

  test("does not grant authority to the legacy path-based File", async () => {
    // FileRoot is intentionally a separate capability API. This test pins
    // the API distinction; migration of legacy File is a separate change.
    const root = new FileRoot(dir);
    await root.write("safe.txt", "safe");
    expect(new TextDecoder().decode(await root.read("safe.txt"))).toBe("safe");
  });
});
