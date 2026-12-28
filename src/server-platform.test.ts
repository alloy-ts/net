import { describe, expect, test } from "vite-plus/test";
import { createServer } from "node:http";
import { once } from "node:events";
import { RegExpRouter, Stack } from "./main.ts";
import * as native from "../dist/index.js";
import { fetch } from "./main.ts";

describe("Stack platform surface", () => {
  test("RegExpRouter can be selected for a native server", async () => {
    const stack = new Stack({ router: new RegExpRouter() });
    stack.get("/from-package", (c) => c.text("packaged"));
    expect(await (await stack.request("/from-package")).text()).toBe("packaged");
    expect(stack).toBeInstanceOf(Stack);
  });

  test("fire() installs a Node fetch listener and warns that it is deprecated", async () => {
    const warnings: unknown[] = [];
    const original = console.warn;
    console.warn = (...args: unknown[]) => {
      warnings.push(args[0]);
    };
    try {
      const stack = new Stack();
      stack.get("/", (c) => c.text("fired"));
      stack.fire();
      expect(warnings.map(String).join(" ")).toMatch(/deprecated/);
      let pending: Promise<Response> | undefined;
      const dispatched = (
        globalThis as unknown as {
          dispatchEvent: (event: {
            type: string;
            request: Request;
            respondWith: (response: Response | Promise<Response>) => void;
          }) => boolean;
        }
      ).dispatchEvent({
        type: "fetch",
        request: new Request("http://localhost/"),
        respondWith(response) {
          pending = Promise.resolve(response);
        },
      });
      expect(dispatched).toBe(true);
      expect(await (await pending)?.text()).toBe("fired");
    } finally {
      console.warn = original;
    }
  });

  test("request() and the listener route custom methods", async () => {
    const stack = new Stack();
    const server = stack.serve({ port: 0 });
    stack.query("/search", (c) => c.text("QUERY"));
    stack.on("PURGE", "/cache", (c) => c.text("PURGE"));
    stack.on("HEAD", "/both", (c) => {
      c.header("x-who", "head");
      c.header("content-length", String(Buffer.byteLength("head-body")));
      return c.text("head-body");
    });
    stack.get("/both", (c) => {
      c.header("x-who", "get");
      return c.text("get-body");
    });
    stack.get("/get-only", (c) => c.text("visible"));
    stack.on("FOO", "/custom", (c) => c.text(`FOO ${c.req.query("q")}`));
    expect(await (await stack.request("/search", { method: "QUERY" })).text()).toBe("QUERY");
    expect(await (await stack.request("/cache", { method: "PURGE" })).text()).toBe("PURGE");
    expect(await (await stack.request("/custom?q=1", { method: "FOO" })).text()).toBe("FOO 1");
    const port = await server.listen();
    try {
      const base = `http://127.0.0.1:${port}`;
      expect(await (await fetch(`${base}/search`, { method: "QUERY" })).text()).toBe("QUERY");
      expect(await (await fetch(`${base}/cache`, { method: "PURGE" })).text()).toBe("PURGE");
      expect(await (await fetch(`${base}/custom?q=1`, { method: "FOO" })).text()).toBe("FOO 1");
      const head = await fetch(`${base}/both`, { method: "HEAD" });
      expect(head.headers.get("x-who")).toBe("head");
      expect(head.headers.get("content-length")).toBe(String(Buffer.byteLength("head-body")));
      expect(await head.text()).toBe("");
      const getOnly = await fetch(`${base}/get-only`, { method: "HEAD" });
      expect(getOnly.headers.get("content-length")).toBeNull();
      expect(await getOnly.text()).toBe("");
      expect(await (await fetch(`${base}/get-only`)).text()).toBe("visible");
    } finally {
      await server.stop();
    }
  });

  test("native request keeps duplicate headers and aborts before the socket is used", async () => {
    const first = new native.net.Request("http://127.0.0.1/", {
      method: "POST",
      headerList: [
        { name: "X-A", value: "1" },
        { name: "Set-Cookie", value: "a=1" },
        { name: "Set-Cookie", value: "b=2" },
      ],
      body: "kept",
    });
    const copy = first.clone();
    const replaced = new native.net.Request(first, { headers: { "X-B": "3" } });
    expect(await copy.text()).toBe("kept");
    expect(first.bodyUsed).toBe(true);
    expect(() => first.clone()).toThrow();
    expect(replaced.getAll("x-a")).toEqual([]);
    expect(replaced.getAll("set-cookie")).toEqual([]);
    expect(replaced.getAll("x-b")).toEqual(["3"]);
    expect(first.getAll("set-cookie")).toEqual(["a=1", "b=2"]);
    expect(first.headerEntries()).toEqual([
      ["x-a", "1"],
      ["set-cookie", "a=1"],
      ["set-cookie", "b=2"],
    ]);

    const flag = new native.net.AbortFlag();
    flag.abort();
    await expect(new native.net.Request("http://127.0.0.1:1/").start(flag)).rejects.toThrow(
      /abort/i,
    );
  });

  test("fetch rejects an aborted in-flight request", async () => {
    const hanging = createServer(() => {});
    hanging.listen(0, "127.0.0.1");
    await once(hanging, "listening");
    const controller = new AbortController();
    const pending = fetch(`http://127.0.0.1:${(hanging.address() as { port: number }).port}/`, {
      signal: controller.signal,
    });
    controller.abort();
    hanging.closeAllConnections();
    try {
      await expect(pending).rejects.toThrow();
    } finally {
      await new Promise<void>((resolve) => hanging.close(() => resolve()));
    }
  });
});
