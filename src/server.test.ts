import { describe, expect, test } from "vite-plus/test";
import { Stack, Response, File, Server, net } from "./main.ts";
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
      expect((await globalThis.fetch(`${base}/bad%GG`)).status).toBe(400);
      expect((await globalThis.fetch(`${base}/hello/%+5`)).status).toBe(400);
      expect((await globalThis.fetch(`${base}/hello/a%20b%GG`)).status).toBe(400);
      expect((await globalThis.fetch(`${base}/hello/%41%2`)).status).toBe(400);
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

test("in-process HEAD suppresses bodies without synthesizing Content-Length", async () => {
  const stack = new Stack();
  stack.get("/plain", (c) => c.text("hello"));
  stack.get(
    "/declared",
    () => new Response("hello", { headers: { "content-length": "5" } }),
  );
  let streamPulls = 0;
  let streamCancels = 0;
  stack.get("/stream", () =>
    new Response(
      new ReadableStream<Uint8Array>({
        pull(controller) {
          streamPulls += 1;
          controller.enqueue(new TextEncoder().encode("stream"));
        },
        cancel() {
          streamCancels += 1;
        },
      }, { highWaterMark: 0 }),
    ),
  );

  const plain = await stack.request("/plain", { method: "HEAD" });
  expect(plain.status).toBe(200);
  expect(plain.headers.get("content-length")).toBeNull();
  expect(await plain.text()).toBe("");

  const declared = await stack.request("/declared", { method: "HEAD" });
  expect(declared.status).toBe(200);
  expect(declared.headers.get("content-length")).toBe("5");
  expect(await declared.text()).toBe("");

  const streamed = await stack.request("/stream", { method: "HEAD" });
  expect(streamed.status).toBe(200);
  expect(streamed.headers.get("content-length")).toBeNull();
  expect(await streamed.text()).toBe("");
  expect(streamPulls).toBe(0);
  expect(streamCancels).toBe(1);
});

test("native HTTP adapter rejects malformed escapes and preserves explicit HEAD length", async () => {
  const stack = new Stack();
  stack.get("/hello", (c) => c.text("hello"));
  stack.get(
    "/declared",
    () => new Response("hello", { headers: { "content-length": "5" } }),
  );
  let streamPulls = 0;
  stack.get("/stream", () =>
    new Response(
      new ReadableStream<Uint8Array>({
        pull(controller) {
          streamPulls += 1;
          controller.enqueue(new TextEncoder().encode("stream"));
          controller.close();
        },
      }, { highWaterMark: 0 }),
    ),
  );
  const server = stack.serve({ port: 0 });
  try {
    const port = await server.listen();
    const base = `http://127.0.0.1:${port}`;

    expect((await globalThis.fetch(`${base}/hello%2`)).status).toBe(400);
    expect((await globalThis.fetch(`${base}/hello%GG`)).status).toBe(400);

    const headWithoutLength = await globalThis.fetch(`${base}/hello`, {
      method: "HEAD",
    });
    expect(headWithoutLength.status).toBe(200);
    expect(headWithoutLength.headers.get("content-length")).toBeNull();
    expect(await headWithoutLength.text()).toBe("");

    const getWithLength = await globalThis.fetch(`${base}/declared`);
    expect(getWithLength.status).toBe(200);
    expect(getWithLength.headers.get("content-length")).toBe("5");
    expect(await getWithLength.text()).toBe("hello");

    const headWithLength = await globalThis.fetch(`${base}/declared`, {
      method: "HEAD",
    });
    expect(headWithLength.status).toBe(200);
    expect(headWithLength.headers.get("content-length")).toBe("5");
    expect(await headWithLength.text()).toBe("");

    const streamedHead = await globalThis.fetch(`${base}/stream`, {
      method: "HEAD",
    });
    expect(streamedHead.status).toBe(200);
    expect(streamedHead.headers.get("content-length")).toBeNull();
    expect(await streamedHead.text()).toBe("");
    expect(streamPulls).toBe(0);
  } finally {
    await server.stop();
  }
});

test("listener preserves explicit HEAD and OPTIONS routes ahead of method fallback", async () => {
  const stack = new Stack();
  stack.get("/explicit", (c) => c.text("get"));
  stack.head("/explicit", (c) =>
    c.text("head").header("x-route", "head").header("content-length", "4"),
  );
  stack.options("/explicit", (c) => c.text("options"));
  stack.get("/get-only", (c) => c.text("get"));
  const server = stack.serve({ port: 0 });
  try {
    const port = await server.listen();
    const base = `http://127.0.0.1:${port}`;

    const explicitHead = await globalThis.fetch(`${base}/explicit`, { method: "HEAD" });
    expect(explicitHead.status).toBe(200);
    expect(explicitHead.headers.get("x-route")).toBe("head");
    expect(explicitHead.headers.get("content-length")).toBe("4");
    expect(await explicitHead.text()).toBe("");

    const explicitOptions = await globalThis.fetch(`${base}/explicit`, { method: "OPTIONS" });
    expect(explicitOptions.status).toBe(200);
    expect(await explicitOptions.text()).toBe("options");

    const implicitOptions = await globalThis.fetch(`${base}/get-only`, { method: "OPTIONS" });
    expect(implicitOptions.status).toBe(405);
    expect(implicitOptions.headers.get("allow")).toBe("GET, HEAD");
    const headFallback = await globalThis.fetch(`${base}/get-only`, { method: "HEAD" });
    expect(headFallback.status).toBe(200);
    expect(await headFallback.text()).toBe("");
  } finally {
    await server.stop();
  }
});

test("queued listener publications coalesce to the latest generation", async () => {
  const server = new Server({
    port: 0,
    routes: { "/initial": () => new Response("initial") },
  });
  const versionBefore = server.version;
  const binding = server.listen();
  server.reload({ routes: { "/first": () => new Response("first") } });
  server.get("/imperative", (c) => c.text("imperative"));
  server.reload({ routes: { "/final": () => new Response("final") } });

  const port = await binding;
  expect(server.version - versionBefore).toBe(1n);
  const base = `http://127.0.0.1:${port}`;
  expect(await (await globalThis.fetch(`${base}/final`)).text()).toBe("final");
  expect((await globalThis.fetch(`${base}/first`)).status).toBe(404);
  expect((await globalThis.fetch(`${base}/imperative`)).status).toBe(404);
  await server.stop();
});

test("overlay reloads during bind and stop publish in call order", async () => {
  const server = new Server({
    port: 0,
    routes: { "/initial": () => new Response("initial") },
  });
  const binding = server.listen();
  server.reload({
    routes: { "/during-bind": () => new Response("bound") },
  });
  let port = await binding;
  let response = await globalThis.fetch(
    `http://127.0.0.1:${port}/during-bind`,
  );
  expect(await response.text()).toBe("bound");

  const stopping = server.stop();
  server.reload({
    routes: { "/during-stop": () => new Response("stopped") },
  });
  await stopping;
  port = await server.listen();
  try {
    response = await globalThis.fetch(
      `http://127.0.0.1:${port}/during-stop`,
    );
    expect(await response.text()).toBe("stopped");
  } finally {
    await server.stop();
  }
});

test("native server replaceStack publishes a direct stack snapshot", async () => {
  const server = new Stack().serve({ port: 0 });
  const replacement = new Stack();
  replacement.get("/replacement", (c) => c.text("replacement"));
  try {
    expect(() => server.reload({ routes: {} })).toThrow(
      "reload needs an overlay config base",
    );
    expect(server.replaceStack(replacement)).toBeGreaterThan(0n);
    const port = await server.listen();
    const response = await globalThis.fetch(
      `http://127.0.0.1:${port}/replacement`,
    );
    expect(response.status).toBe(200);
    expect(await response.text()).toBe("replacement");
  } finally {
    await server.stop();
  }
});

test("native HTTP adapter keeps credentialed CORS fail-closed", async () => {
  const stack = new Stack();
  stack.use("/*", net.cors({ allowCredentials: true }));
  stack.get("/hello", (c) => c.text("hello"));
  const server = stack.serve({ port: 0 });
  try {
    const port = await server.listen();
    const response = await globalThis.fetch(
      `http://127.0.0.1:${port}/hello`,
      { headers: { origin: "https://attacker.example" } },
    );
    expect(response.headers.get("access-control-allow-origin")).toBeNull();
    expect(response.headers.get("access-control-allow-credentials")).toBeNull();
  } finally {
    await server.stop();
  }
});

test("overlay registrations after reload reach the active listener", async () => {
  const server = new Server({
    port: 0,
    routes: { "/before": () => new Response("before") },
  });
  server.reload({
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
