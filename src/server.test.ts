import { describe, expect, test } from "vite-plus/test";
import { Stack, Response, File, Server } from "./main.ts";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { join } from "node:path";

describe("Rocket Stack", () => {
  test("static, dynamic, async method, wildcard, redirect, file and fallback routes over HTTP", async () => {
    const dir = await mkdtemp(join(tmpdir(), "alloy-server-"));
    const icon = join(dir, "favicon.ico");
    await writeFile(icon, new Uint8Array([0, 255, 1]));
    const stack = new Stack({
      routes: {
        "/api/status": new Response("healthy", { status: 201, headers: { "x-test": "static" } }),
        "/users/:id": (req) => new Response(`Hello User ${req.params["id"]}!`),
        "/api/posts": {
          GET: () => new Response("List posts"),
          POST: async (req) =>
            Response.json({ created: true, ...((await req.json()) as Record<string, unknown>) }),
        },
        "/api/*": Response.json({ message: "Not found" }, { status: 404 }),
        "/blog/hello": Response.redirect("/blog/hello/world"),
        "/favicon.ico": new File(icon, { type: "image/x-icon" }),
        "/bad": () => {
          throw new Error("handler failure");
        },
      },
      fetch: (req) => new Response(new URL(req.url).pathname, { status: 404 }),
    });
    const server = stack.serve({ port: 0 });
    try {
      const port = await server.listen();
      expect(port).toBeGreaterThan(0);
      expect(server.listening).toBe(true);
      const base = `http://127.0.0.1:${port}`;
      const status = await globalThis.fetch(`${base}/api/status`);
      expect(status.status).toBe(201);
      expect(status.headers.get("x-test")).toBe("static");
      expect(await status.text()).toBe("healthy");
      expect(await (await globalThis.fetch(`${base}/api/status`)).text()).toBe("healthy");
      expect(await (await globalThis.fetch(`${base}/users/a%20b`)).text()).toBe("Hello User a b!");
      expect(
        await (
          await globalThis.fetch(`${base}/api/posts`, {
            method: "POST",
            body: JSON.stringify({ title: "post" }),
          })
        ).json(),
      ).toEqual({ created: true, title: "post" });
      expect((await globalThis.fetch(`${base}/api/unknown`)).status).toBe(404);
      expect(
        (await globalThis.fetch(`${base}/blog/hello`, { redirect: "manual" })).headers.get(
          "location",
        ),
      ).toBe("/blog/hello/world");
      expect(
        new Uint8Array(await (await globalThis.fetch(`${base}/favicon.ico`)).arrayBuffer()),
      ).toEqual(new Uint8Array([0, 255, 1]));
      expect(await (await globalThis.fetch(`${base}/missing`)).text()).toBe("/missing");
      expect((await globalThis.fetch(`${base}/bad`)).status).toBe(500);
      // start() blocks: does not resolve while listening,
      // resolves after stop().
      let resolved = false;
      const running = server.start().then(() => {
        resolved = true;
      });
      await delay(20);
      expect(resolved).toBe(false);
      await server.stop();
      await running;
      expect(resolved).toBe(true);
    } finally {
      await server.stop();
      await rm(dir, { recursive: true, force: true });
    }
    expect(server.listening).toBe(false);
    const restarted = server.start();
    await server.ready;
    expect(server.listening).toBe(true);
    await server.stop();
    await restarted;
  });
  test("bind failure rejects and stop releases the port", async () => {
    const first = new Stack().serve({ port: 0 });
    await first.listen();
    const second = new Stack().serve({ port: first.port });
    try {
      await expect(second.start()).rejects.toThrow();
    } finally {
      await first.stop();
      await second.stop();
    }
    const running = second.start();
    await second.ready;
    await second.stop();
    await running;
  });
});

test("drain timeout is capped at thirty seconds", () => {
  expect(() => new Server({ drainTimeoutMs: 30_001 })).toThrow(/30000/);
  expect(() => new Server({ drainTimeoutMs: 30_000 })).not.toThrow();
});

test("request bindings preserve JavaScript object identity and prototypes", async () => {
  class Bindings {
    marker = Symbol("binding-marker");
    read() {
      return "same-object";
    }
  }
  const bindings = new Bindings();
  const stack = new Stack();
  stack.get("/bindings", (context) => {
    const env = context.env as unknown as Bindings;
    return context.text(
      String(
        env === bindings &&
          env instanceof Bindings &&
          env.marker === bindings.marker &&
          env.read() === "same-object",
      ),
    );
  });

  const response = await stack.request("/bindings", undefined, bindings);
  expect(await response.text()).toBe("true");
});

test("direct Stack empty reload is a no-op and undefined is not Keep", () => {
  const server = new Server(new Stack(), { port: 0 });
  expect(server.reload({})).toBe(server);
  expect(() => server.reload({ port: undefined } as never)).toThrow(/undefined/);
});

test("retained Stack and basePath handles cannot republish a retired builder", async () => {
  const original = new Stack();
  original.get("/before", (context) => context.text("before"));
  const originalBase = original.basePath("/v1");
  const server = new Server(original, { port: 0 });
  const replacement = new Stack();
  replacement.get("/after", (context) => context.text("after"));

  server.replaceStack(replacement);
  // Both handles still point at the old registration view. Their
  // publication must use the server's new authoritative builder.
  original.get("/stale", (context) => context.text("stale"));
  originalBase.get("/stale-base", (context) => context.text("stale base"));

  try {
    const port = await server.listen();
    const base = `http://127.0.0.1:${port}`;
    expect(await (await globalThis.fetch(`${base}/after`)).text()).toBe("after");
    expect((await globalThis.fetch(`${base}/before`)).status).toBe(404);
    expect((await globalThis.fetch(`${base}/stale`)).status).toBe(404);
    expect((await globalThis.fetch(`${base}/v1/stale-base`)).status).toBe(404);
  } finally {
    await server.stop();
  }
});

test("the packaged Rocket server keeps a standalone Node process alive", async () => {
  const entry = fileURLToPath(new URL("../dist/index.mjs", import.meta.url));
  const script = `import { Stack, Response } from ${JSON.stringify(entry)};
    const server = new Stack({ routes: { "/": new Response("alive") } }).serve({ port: 0 });
    void server.start(); console.log(await server.ready);`;
  const child = spawn(process.execPath, ["--input-type=module", "-e", script], {
    stdio: ["ignore", "pipe", "pipe"],
  });
  try {
    const [output] = await Promise.race([
      once(child.stdout, "data"),
      once(child, "exit").then(([code]) => {
        throw new Error(`server exited before listening: ${code}`);
      }),
    ]);
    const port = Number(output.toString().trim());
    await delay(100);
    expect(child.exitCode).toBeNull();
    expect(await (await globalThis.fetch(`http://127.0.0.1:${port}/`)).text()).toBe("alive");
  } finally {
    if (child.exitCode === null) {
      child.kill("SIGKILL");
      await once(child, "exit");
    }
  }
});
