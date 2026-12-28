import { describe, expect, test } from "vite-plus/test";
import { Stack, Response, File, Server } from "./main.ts";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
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

test("overlay registrations after reload reach the active listener", async () => {
  const server = new Server({
    port: 0,
    routes: { "/before": () => new Response("before") },
  });
  await server.reload({
    routes: { "/after": () => new Response("after") },
  });
  server.get("/late", (c) => c.text("late"));
  try {
    const port = await server.listen();
    const base = `http://127.0.0.1:${port}`;
    expect(await (await globalThis.fetch(`${base}/after`)).text()).toBe("after");
    expect(await (await globalThis.fetch(`${base}/late`)).text()).toBe("late");
    expect((await globalThis.fetch(`${base}/before`)).status).toBe(404);
  } finally {
    await server.stop();
  }
});

test("Rust and TypeScript reload queues follow the shared Gate B fixture", async () => {
  type Fixture = {
    cases: Array<{
      id: string;
      transition: "binding" | "stopping";
      reloads: Array<{ id: string; routes?: string[]; timeout_ms?: number }>;
      expected_routes: string[];
    }>;
  };
  const fixture = JSON.parse(
    await readFile(new URL("./fixtures/conformance/gate-b-reload.json", import.meta.url), "utf8"),
  ) as Fixture;

  for (const scenario of fixture.cases) {
    const server = new Server({
      port: 0,
      host: "127.0.0.1",
      routes: { "/before": () => new Response("before") },
    });
    let transition: Promise<number> | Promise<void>;
    if (scenario.transition === "binding") {
      transition = server.listen();
    } else {
      await server.listen();
      transition = server.stop();
    }

    const queued = scenario.reloads.map((reload) => {
      const patch: Parameters<Server["reload"]>[0] = {};
      if (reload.routes) {
        patch.routes = Object.fromEntries(
          reload.routes.map((path) => [path, () => new Response(path)]),
        );
      }
      if (reload.timeout_ms !== undefined) patch.timeoutMs = reload.timeout_ms;
      return server.reload(patch);
    });

    try {
      await transition;
      await Promise.all(queued);
      const port = scenario.transition === "stopping" ? await server.listen() : server.port;
      const base = `http://127.0.0.1:${port}`;
      for (const path of scenario.expected_routes) {
        expect(await (await globalThis.fetch(`${base}${path}`)).text()).toBe(path);
      }
      expect((await globalThis.fetch(`${base}/before`)).status).toBe(404);
    } finally {
      await server.stop();
    }
  }
});

test("reload queues during binding and commits after the listener is ready", async () => {
  const server = new Server({
    port: 0,
    routes: { "/before": () => new Response("before") },
  });
  const listening = server.listen();
  const firstReload = server.reload({
    routes: { "/after": () => new Response("after") },
  });
  const secondReload = server.reload({ timeoutMs: 250 });
  try {
    const port = await listening;
    await Promise.all([firstReload, secondReload]);
    const base = `http://127.0.0.1:${port}`;
    expect(await (await globalThis.fetch(`${base}/after`)).text()).toBe("after");
    expect((await globalThis.fetch(`${base}/before`)).status).toBe(404);
  } finally {
    await server.stop();
  }
});

test("reload queues during stopping and preserves ordered patches", async () => {
  const server = new Server({
    port: 0,
    routes: { "/before": () => new Response("before") },
  });
  await server.listen();
  const stopping = server.stop();
  const firstReload = server.reload({
    routes: { "/after": () => new Response("after") },
  });
  const secondReload = server.reload({ timeoutMs: 250 });
  await stopping;
  await Promise.all([firstReload, secondReload]);
  try {
    const port = await server.listen();
    const base = `http://127.0.0.1:${port}`;
    expect(await (await globalThis.fetch(`${base}/after`)).text()).toBe("after");
    expect((await globalThis.fetch(`${base}/before`)).status).toBe(404);
  } finally {
    await server.stop();
  }
});

test("a stable reload validates before an immediately following stop", async () => {
  const server = new Server({
    port: 0,
    host: "127.0.0.1",
    routes: { "/before": () => new Response("before") },
  });
  await server.listen();
  const invalid = server.reload({ port: server.port + 1 });
  const stopping = server.stop();
  await expect(invalid).rejects.toThrow(/bound port or host/);
  await stopping;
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
