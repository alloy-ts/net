import { describe, expect, test } from "vite-plus/test";
import { Server, Stack, net, serve } from "./main.ts";

describe("serve overlay", () => {
  test("routes, method map, static response, fallback, middleware, error — live", async () => {
    const server = serve({
      port: 0,
      hostname: "127.0.0.1",
      middleware: [
        async (c, next) => {
          await next();
          c.header("x-overlay", "1");
        },
      ],
      routes: {
        "/ping": (c) => c.text("pong"),
        "/users/:id": (c) => new Response(c.req.param("id")),
        "/status": () => new Response("OK"),
        "/posts": {
          GET: () => new Response("list"),
          POST: async (c) => new Response(`created:${await c.req.text()}`),
        },
        "/boom": () => {
          throw new Error("boom");
        },
      },
      fetch: (c) => new Response(`fallback:${new URL(c.req.url).pathname}`, { status: 404 }),
      error: (error) => new Response(`handled:${(error as Error).message}`, { status: 500 }),
    });
    try {
      const port = await server.ready;
      expect(server).toBeInstanceOf(Server);
      expect(server.listening).toBe(true);
      expect(server.port).toBe(port);
      expect(server.host).toBe("127.0.0.1");
      const base = `http://127.0.0.1:${port}`;
      const ping = await fetch(`${base}/ping`);
      expect(await ping.text()).toBe("pong");
      expect(ping.headers.get("x-overlay")).toBe("1");
      expect(await (await fetch(`${base}/users/42`)).text()).toBe("42");
      expect(await (await fetch(`${base}/status`)).text()).toBe("OK");
      expect(await (await fetch(`${base}/status`)).text()).toBe("OK");
      expect(await (await fetch(`${base}/posts`)).text()).toBe("list");
      const posted = await fetch(`${base}/posts`, { method: "POST", body: "hello" });
      expect(await posted.text()).toBe("created:hello");
      const wrongMethod = await fetch(`${base}/posts`, { method: "DELETE" });
      expect(wrongMethod.status).toBe(405);
      expect(wrongMethod.headers.get("allow")).toContain("GET");
      expect(wrongMethod.headers.get("allow")).toContain("POST");
      expect(wrongMethod.headers.get("allow")).toContain("HEAD");
      const head = await fetch(`${base}/posts`, { method: "HEAD" });
      expect(head.status).toBe(200);
      expect(await head.text()).toBe("");
      const missing = await fetch(`${base}/nowhere`);
      expect(missing.status).toBe(404);
      expect(await missing.text()).toBe("fallback:/nowhere");
      const boom = await fetch(`${base}/boom`);
      expect(boom.status).toBe(500);
      expect(await boom.text()).toBe("handled:boom");

      // Reload swaps routes without rebinding.
      server.reload({ routes: { "/ping": () => new Response("pong-2") } });
      expect(server.port).toBe(port);
      expect(await (await fetch(`${base}/ping`)).text()).toBe("pong-2");
      expect((await fetch(`${base}/users/42`)).status).toBe(404);
      // null clears, undefined keeps: clear fetch fallback + error.
      server.reload({ fetch: null, error: null, port: 0 });
      expect(server.port).toBe(port);
      expect((await fetch(`${base}/nowhere`)).status).toBe(404);
    } finally {
      await server.stop();
    }
    expect(server.listening).toBe(false);
  });

  test("namespace surface and unsupported options throw", () => {
    expect((net as Record<string, unknown>).serve).toBe(serve);
    expect((net as Record<string, unknown>).Server).toBe(Server);
    expect((net as Record<string, unknown>).createServer).toBeUndefined();
    expect(() => serve({ websocket: {} } as never)).toThrow(/websocket/);
    expect(() => serve({ idleTimeout: 10 } as never)).toThrow(/idleTimeout/);
  });
});

describe("new Server(stackOrHandler)", () => {
  test("stack form: not listening until listen(port, host), then stop", async () => {
    const stack = new Stack();
    stack.get("/ping", (c) => c.text("pong"));
    const server = new Server(stack);
    expect(server).toBeInstanceOf(Server);
    expect(server.listening).toBe(false);
    const port = await server.listen(0, "127.0.0.1");
    try {
      expect(server.listening).toBe(true);
      expect(await (await fetch(`http://127.0.0.1:${port}/ping`)).text()).toBe("pong");
      // Routes registered after construction still dispatch.
      stack.get("/late", (c) => c.text("late"));
      expect(await (await fetch(`http://127.0.0.1:${port}/late`)).text()).toBe("late");
    } finally {
      await server.close();
    }
    expect(server.listening).toBe(false);
  });

  test("handler form: single Context-first handler", async () => {
    const server = new Server(
      (c) => new Response(`${c.req.method} ${new URL(c.req.url).pathname}`),
    );
    expect(server).toBeInstanceOf(Server);
    expect(server.listening).toBe(false);
    const port = await server.listen({ port: 0 });
    try {
      expect(await (await fetch(`http://127.0.0.1:${port}/anything`)).text()).toBe("GET /anything");
    } finally {
      await server.stop();
    }
  });
});

describe("Server application surface", () => {
  test("new Server() registers routes directly; fetch/request in-process", async () => {
    const server = new Server();
    const sub = new Stack();
    sub.get("/sub", (c) => c.text("sub"));
    server
      .use(async (c, next) => {
        await next();
        c.header("x-app", "1");
      })
      .get("/ping", (c) => c.text("pong"))
      .post("/echo", async (c) => c.text(await c.req.text()))
      .put("/put", (c) => c.text("put"))
      .delete("/del", (c) => c.text("del"))
      .patch("/patch", (c) => c.text("patch"))
      .all("/all", (c) => c.text("all"))
      .on("PURGE", "/purge", (c) => c.text("purge"))
      .route("/api", sub)
      .notFound((c) => c.text("missing", 404))
      .onError((err, c) => c.text(`err:${err.message}`, 500));
    server.get("/boom", () => {
      throw new Error("boom");
    });
    const api = server.basePath("/v2");
    api.get("/ping", (c) => c.text("pong-v2"));

    expect(server.listening).toBe(false);
    // Serverless shape: export default server, platform calls fetch.
    const ping = await server.fetch(new Request("http://localhost/ping"));
    expect(await ping.text()).toBe("pong");
    expect(ping.headers.get("x-app")).toBe("1");
    expect(
      await (
        await server.fetch(new Request("http://localhost/echo", { method: "POST", body: "hi" }))
      ).text(),
    ).toBe("hi");
    expect(await (await server.request("/put", { method: "PUT" })).text()).toBe("put");
    expect(await (await server.request("/del", { method: "DELETE" })).text()).toBe("del");
    expect(await (await server.request("/patch", { method: "PATCH" })).text()).toBe("patch");
    expect(await (await server.request("/all")).text()).toBe("all");
    expect(await (await server.request("/purge", { method: "PURGE" })).text()).toBe("purge");
    expect(await (await server.request("/api/sub")).text()).toBe("sub");
    expect(await (await server.request("/v2/ping")).text()).toBe("pong-v2");
    const missing = await server.request("/nowhere");
    expect(missing.status).toBe(404);
    expect(await missing.text()).toBe("missing");
    const boom = await server.request("/boom");
    expect(boom.status).toBe(500);
    expect(await boom.text()).toBe("err:boom");
    // env passes through fetch(request, env, ctx).
    server.get("/env", (c) => c.text(String((c.env as { TOKEN?: string }).TOKEN)));
    expect(
      await (await server.fetch(new Request("http://localhost/env"), { TOKEN: "s3cret" })).text(),
    ).toBe("s3cret");
  });

  test("start() blocks until stop(); ready gives the bound port", async () => {
    const server = new Server({ port: 0, host: "127.0.0.1" });
    server.get("/ping", (c) => c.text("pong"));
    let resolved = false;
    const running = server.start().then(() => {
      resolved = true;
    });
    const port = await server.ready;
    try {
      expect(server.listening).toBe(true);
      expect(await (await fetch(`http://127.0.0.1:${port}/ping`)).text()).toBe("pong");
      await new Promise((res) => setTimeout(res, 20));
      expect(resolved).toBe(false);
      await expect(server.start()).rejects.toThrow(/already started/);
    } finally {
      await server.stop();
    }
    await running;
    expect(resolved).toBe(true);
    expect(server.listening).toBe(false);
  });
});

describe("serve option contracts", () => {
  test("unknown keys, host/hostname conflict, bad timeoutMs/port throw", () => {
    expect(() => serve({ nope: 1 } as never)).toThrow(/unknown serve option/);
    expect(
      () => new Server({ routes: { "/unsafe": { constructor: () => new Response("bad") } } }),
    ).toThrow(/invalid HTTP method token|unsupported method/i);
    expect(
      () => new Server({ routes: { "/unsafe": { "bad method": () => new Response("bad") } } }),
    ).toThrow(/invalid HTTP method token/);
    expect(() => new Server({ host: "a", hostname: "b" })).toThrow(/conflict/);
    expect(() => new Server({ timeoutMs: -1 })).toThrow(RangeError);
    expect(() => new Server({ timeoutMs: Number.NaN })).toThrow(RangeError);
    expect(() => new Server({ drainTimeoutMs: -1 })).toThrow(RangeError);
    expect(() => new Server({ drainTimeoutMs: Number.NaN })).toThrow(RangeError);
    expect(() => new Server({ drainTimeoutMs: 60001 })).toThrow(RangeError);
    expect(() => new Server({ port: 70000 })).toThrow(RangeError);
    // timeoutMs 0 disables; drainTimeoutMs 0 means no graceful wait.
    expect(
      new Server({
        timeoutMs: 0,
        drainTimeoutMs: 0,
        host: "127.0.0.1",
        hostname: "127.0.0.1",
      }),
    ).toBeInstanceOf(Server);
    const fixedDrain = new Server({ drainTimeoutMs: 125 });
    expect(() => fixedDrain.reload({ drainTimeoutMs: 250 })).toThrow(
      /fixed when the Server is constructed/,
    );
    fixedDrain.reload({ drainTimeoutMs: 125 });
  });

  test("port before ready is the configured port; url/address shape", async () => {
    const server = new Server({ port: 0, host: "127.0.0.1" });
    server.get("/ping", (c) => c.text("pong"));
    expect(server.port).toBe(0);
    expect(server.listening).toBe(false);
    const running = server.start();
    const port = await server.ready;
    try {
      expect(port).toBeGreaterThan(0);
      expect(server.port).toBe(port);
      expect(server.url).toBe(`http://127.0.0.1:${port}/`);
      expect(server.address()).toEqual({ port, host: "127.0.0.1" });
    } finally {
      await server.stop();
    }
    await running;
  });

  test("same stack, two servers, independent listeners", async () => {
    const stack = new Stack();
    stack.get("/ping", (c) => c.text("pong"));
    const a = new Server(stack, { port: 0, host: "127.0.0.1" });
    const b = new Server(stack, { port: 0, host: "127.0.0.1" });
    const [portA, portB] = await Promise.all([a.listen(), b.listen()]);
    try {
      expect(portA).not.toBe(portB);
      expect(await (await fetch(`http://127.0.0.1:${portA}/ping`)).text()).toBe("pong");
      expect(await (await fetch(`http://127.0.0.1:${portB}/ping`)).text()).toBe("pong");
      await a.stop();
      expect(a.listening).toBe(false);
      expect(b.listening).toBe(true);
      expect(await (await fetch(`http://127.0.0.1:${portB}/ping`)).text()).toBe("pong");
    } finally {
      await a.stop();
      await b.stop();
    }
  });
});

describe("ActiveSlot + specificity conformance", () => {
  test("specificity, 405/Allow, HEAD, OPTIONS, static factory rule", async () => {
    const server = new Server({
      routes: {
        "/users/:id": (c) => c.text(`id:${c.req.param("id")}`),
        "/users/me": (c) => c.text("me"),
        "/posts": { GET: () => new Response("list") },
      },
    });
    expect(await (await server.request("/users/me")).text()).toBe("me");
    expect(await (await server.request("/users/42")).text()).toBe("id:42");
    // Imperative POST joins the same path: (path, method) matching.
    server.post("/posts", (c) => c.text("created", 201));
    expect((await server.request("/posts", { method: "POST" })).status).toBe(201);
    const wrong = await server.request("/posts", { method: "DELETE" });
    expect(wrong.status).toBe(405);
    expect(wrong.headers.get("allow")).toBe("GET, HEAD, POST");
    expect((await server.request("/posts", { method: "OPTIONS" })).status).toBe(405);
    const head = await server.request("/posts", { method: "HEAD" });
    expect(head.status).toBe(200);
    expect(await head.text()).toBe("");
    expect(() => new Server({ routes: { "/x": new Response("body") } })).toThrow(/factory/);
  });

  test("imperative survives reload Keep; failed reload keeps live; direct throws", async () => {
    const server = serve({
      port: 0,
      host: "127.0.0.1",
      routes: { "/ping": (c) => c.text("pong") },
    });
    try {
      const port = await server.ready;
      const base = `http://127.0.0.1:${port}`;
      server.get("/imperative", (c) => c.text("kept"));
      const before = server.stack;
      server.reload({ timeoutMs: 5000 });
      expect(server.stack).toBe(before);
      expect(await (await fetch(`${base}/imperative`)).text()).toBe("kept");
      expect(() => server.reload({ routes: { "/x": new Response("body") } })).toThrow(/factory/);
      expect(await (await fetch(`${base}/ping`)).text()).toBe("pong");
      // Concurrent registration + reload (serialized, no lost update).
      server.get("/late", (c) => c.text("late"));
      server.reload({ timeoutMs: null });
      expect(await (await fetch(`${base}/late`)).text()).toBe("late");
    } finally {
      await server.stop();
    }
    const direct = new Server(new Stack());
    expect(() => direct.reload({ timeoutMs: 1 })).toThrow(/overlay config base/);
  });

  test("post-reload registrations and pre-reload Stack handles publish to the listener", async () => {
    const server = serve({
      port: 0,
      host: "127.0.0.1",
      routes: { "/initial": (c) => c.text("initial") },
    });
    try {
      const port = await server.ready;
      const base = `http://127.0.0.1:${port}`;
      const staleStack = server.stack;
      expect(staleStack).toBeInstanceOf(Stack);
      const staleBase = server.basePath("/v1");

      server.reload({ routes: { "/current": (c) => c.text("current") } });
      server.get("/late", (c) => c.text("late"));
      staleStack
        .get("/from-old-stack", (c) => c.text("old-stack-handle"))
        .get("/from-old-stack-2", (c) => c.text("old-stack-handle-2"));
      staleBase
        .get("/from-old-base", (c) => c.text("old-base-handle"))
        .get("/from-old-base-2", (c) => c.text("old-base-handle-2"));

      for (const [path, expected] of [
        ["/current", "current"],
        ["/late", "late"],
        ["/from-old-stack", "old-stack-handle"],
        ["/from-old-stack-2", "old-stack-handle-2"],
        ["/v1/from-old-base", "old-base-handle"],
        ["/v1/from-old-base-2", "old-base-handle-2"],
      ] as const) {
        const network = await fetch(`${base}${path}`);
        const inProcess = await server.request(path);
        expect(network.status, path).toBe(200);
        expect(await network.text()).toBe(expected);
        expect(inProcess.status, path).toBe(200);
        expect(await inProcess.text()).toBe(expected);
      }
      expect((await fetch(`${base}/initial`)).status).toBe(404);
      expect((await server.request("/initial")).status).toBe(404);
    } finally {
      await server.stop();
    }
  });

  test("in-flight request drains on old generation incl. stream", async () => {
    let release!: () => void;
    const gate = new Promise<void>((res) => {
      release = res;
    });
    const server = new Server({
      routes: {
        "/version": async (c) => {
          await gate;
          return c.text("v1");
        },
      },
    });
    const first = server.request("/version");
    server.reload({ routes: { "/version": (c) => c.text("v2") } });
    expect(await (await server.request("/version")).text()).toBe("v2");
    release();
    expect(await (await first).text()).toBe("v1");
  });

  test("streaming request body is not buffered before handler reads", async () => {
    const server = new Server();
    server.post("/echo-first", async (c) => {
      const reader = c.req.raw.body!.getReader();
      const first = await reader.read();
      return c.text(new TextDecoder().decode(first.value));
    });
    let controller!: ReadableStreamDefaultController<Uint8Array>;
    const body = new ReadableStream<Uint8Array>({
      start(c) {
        controller = c;
      },
    });
    const response = server.fetch(
      new Request("http://localhost/echo-first", {
        method: "POST",
        body,
        // @ts-expect-error duplex required for stream bodies
        duplex: "half",
      }),
    );
    controller.enqueue(new TextEncoder().encode("chunk-1"));
    // Handler answers from the first chunk before the stream ends:
    // proof dispatch did not buffer the whole body first.
    const res = await Promise.race([
      response,
      new Promise<never>((_, reject) => setTimeout(() => reject(new Error("buffered")), 2000)),
    ]);
    expect(await res.text()).toBe("chunk-1");
    controller.close();
  });

  test("detached next() rejects; c.signal aborts on timeout", async () => {
    const detached = new Server();
    detached.use(async (_c, next) => {
      void next();
      return new Response("early");
    });
    detached.get("/x", (c) => c.text("x"));
    const res = await detached.request("/x");
    expect(res.status).toBe(500);

    const timed = new Server({ timeoutMs: 30 });
    let aborted = false;
    timed.get("/slow", async (c) => {
      c.signal.addEventListener("abort", () => {
        aborted = true;
      });
      await new Promise((res) => setTimeout(res, 200));
      return c.text("slow");
    });
    const slow = await timed.request("/slow");
    expect(slow.status).toBe(504);
    await new Promise((res) => setTimeout(res, 60));
    expect(aborted).toBe(true);
  });

  test("lifecycle races: listen adopts binding, stop during binding, restart port 0", async () => {
    const server = new Server({ port: 0, host: "127.0.0.1" });
    server.get("/ping", (c) => c.text("pong"));
    const running = server.start();
    const port = await server.listen();
    expect(port).toBeGreaterThan(0);
    await expect(server.listen()).rejects.toThrow(/already listening/);
    await server.stop();
    await running;
    expect(server.listening).toBe(false);
    expect(server.port).toBe(0);
    const port2 = await server.listen();
    expect(port2).toBeGreaterThan(0);
    await server.stop();
    await server.stop(); // idempotent

    const stopping = new Server({ port: 0, host: "127.0.0.1" });
    const startPromise = stopping.start();
    await stopping.stop();
    await startPromise;
    expect(stopping.listening).toBe(false);

    // A new blocking start requested while the prior stop is still
    // draining waits for that transition, then binds a fresh listener.
    const restarting = new Server({ port: 0, host: "127.0.0.1" });
    const firstStart = restarting.start();
    await restarting.ready;
    const stopInProgress = restarting.stop();
    const secondStart = restarting.start();
    await stopInProgress;
    const secondPort = await restarting.ready;
    expect(secondPort).toBeGreaterThan(0);
    expect(restarting.listening).toBe(true);
    await restarting.stop();
    await firstStart;
    await secondStart;
    expect(restarting.listening).toBe(false);
  });

  test("serve bind failure rejects ready, no unhandled rejection", async () => {
    const first = serve({ port: 0, host: "127.0.0.1", routes: { "/": () => new Response("ok") } });
    const port = await first.ready;
    const unhandled: unknown[] = [];
    const onUnhandled = (reason: unknown) => unhandled.push(reason);
    process.on("unhandledRejection", onUnhandled);
    try {
      const second = serve({ port, host: "127.0.0.1", routes: { "/": () => new Response("no") } });
      await expect(second.ready).rejects.toThrow();
      await new Promise((res) => setTimeout(res, 30));
      expect(unhandled).toEqual([]);
      await second.stop();
    } finally {
      process.off("unhandledRejection", onUnhandled);
      await first.stop();
    }
  });
  test("aborts c.signal when the HTTP client disconnects before the handler responds", async () => {
    let entered!: () => void;
    let aborted!: () => void;
    const handlerEntered = new Promise<void>((resolve) => {
      entered = resolve;
    });
    const signalAborted = new Promise<void>((resolve) => {
      aborted = resolve;
    });
    let observedAbort = false;
    const server = new Server({
      port: 0,
      host: "127.0.0.1",
      routes: {
        "/wait": async (c) => {
          c.signal.addEventListener(
            "abort",
            () => {
              observedAbort = true;
              aborted();
            },
            { once: true },
          );
          entered();
          await new Promise<void>((resolve) => {
            c.signal.addEventListener("abort", () => resolve(), { once: true });
          });
          return c.text("late");
        },
      },
    });
    const running = server.start();
    try {
      const port = await server.ready;
      const controller = new AbortController();
      const request = fetch(`http://127.0.0.1:${port}/wait`, { signal: controller.signal });
      await handlerEntered;
      controller.abort();
      await expect(request).rejects.toThrow();
      await Promise.race([
        signalAborted,
        new Promise<never>((_, reject) => {
          setTimeout(() => reject(new Error("framework signal was not aborted")), 1000);
        }),
      ]);
      expect(observedAbort).toBe(true);
    } finally {
      await server.stop();
      await running;
    }
  });
});

describe("N-API graceful drain behavior", () => {
  test("keeps an active request alive while it completes within the drain window", async () => {
    let entered!: () => void;
    let release!: () => void;
    const handlerEntered = new Promise<void>((resolve) => {
      entered = resolve;
    });
    const handlerGate = new Promise<void>((resolve) => {
      release = resolve;
    });
    const server = new Server({
      port: 0,
      host: "127.0.0.1",
      drainTimeoutMs: 500,
      routes: {
        "/wait": async (c) => {
          entered();
          await handlerGate;
          return c.text("drained");
        },
      },
    });
    const running = server.start();
    try {
      const port = await server.ready;
      const responsePromise = fetch(`http://127.0.0.1:${port}/wait`);
      await handlerEntered;

      let stopped = false;
      const stopping = server.stop().then(() => {
        stopped = true;
      });
      await new Promise((resolve) => setTimeout(resolve, 30));
      expect(stopped).toBe(false);

      release();
      const response = await responsePromise;
      expect(response.status).toBe(200);
      expect(await response.text()).toBe("drained");
      await stopping;
      await running;
      expect(server.listening).toBe(false);
    } finally {
      release();
      await server.stop();
      await running;
    }
  });

  test("force-closes and aborts an active request when the N-API drain deadline expires", async () => {
    let entered!: () => void;
    let aborted!: () => void;
    const handlerEntered = new Promise<void>((resolve) => {
      entered = resolve;
    });
    const signalAborted = new Promise<void>((resolve) => {
      aborted = resolve;
    });
    let observedAbort = false;
    const server = new Server({
      port: 0,
      host: "127.0.0.1",
      drainTimeoutMs: 60,
      routes: {
        "/wait": async (c) => {
          c.signal.addEventListener(
            "abort",
            () => {
              observedAbort = true;
              aborted();
            },
            { once: true },
          );
          entered();
          await new Promise<void>(() => {});
          return new Response("unreachable");
        },
      },
    });
    const running = server.start();
    let requestOutcome: Promise<Response | Error> | undefined;
    try {
      const port = await server.ready;
      requestOutcome = fetch(`http://127.0.0.1:${port}/wait`).then(
        (response) => response,
        (error: unknown) => error as Error,
      );
      await handlerEntered;

      const started = Date.now();
      await server.stop();
      expect(Date.now() - started).toBeGreaterThanOrEqual(40);
      await running;
      expect(server.listening).toBe(false);
      await Promise.race([
        signalAborted,
        new Promise<never>((_, reject) =>
          setTimeout(() => reject(new Error("drain did not abort c.signal")), 1000),
        ),
      ]);
      expect(observedAbort).toBe(true);

      const outcome = await requestOutcome;
      if (outcome instanceof globalThis.Response) {
        expect(outcome.status).not.toBe(200);
      } else {
        expect(outcome).toBeInstanceOf(Error);
      }
    } finally {
      await server.stop();
      await running;
    }
  });

  test("aborts an active response stream when the N-API drain deadline expires", async () => {
    let entered!: () => void;
    let aborted!: () => void;
    let streamCancelled!: () => void;
    const handlerEntered = new Promise<void>((resolve) => {
      entered = resolve;
    });
    const signalAborted = new Promise<void>((resolve) => {
      aborted = resolve;
    });
    const sourceCancelled = new Promise<void>((resolve) => {
      streamCancelled = resolve;
    });
    const server = new Server({
      port: 0,
      host: "127.0.0.1",
      drainTimeoutMs: 60,
      routes: {
        "/stream": async (c) => {
          c.signal.addEventListener("abort", () => aborted(), { once: true });
          const body = new ReadableStream<Uint8Array>({
            start(controller) {
              controller.enqueue(new TextEncoder().encode("first"));
              entered();
            },
            pull() {
              return new Promise<void>(() => {});
            },
            cancel() {
              streamCancelled();
            },
          });
          return new Response(body);
        },
      },
    });
    const running = server.start();
    try {
      const port = await server.ready;
      const response = await fetch(`http://127.0.0.1:${port}/stream`);
      const reader = response.body!.getReader();
      const first = await reader.read();
      expect(new TextDecoder().decode(first.value)).toBe("first");
      await handlerEntered;

      await server.stop();
      await running;
      await Promise.all([
        Promise.race([
          signalAborted,
          new Promise<never>((_, reject) =>
            setTimeout(() => reject(new Error("drain did not abort streamed c.signal")), 1000),
          ),
        ]),
        Promise.race([
          sourceCancelled,
          new Promise<never>((_, reject) =>
            setTimeout(() => reject(new Error("drain did not cancel response stream")), 1000),
          ),
        ]),
      ]);
    } finally {
      await server.stop();
      await running;
    }
  });

  test("zero N-API drain timeout skips the graceful wait and closes active requests", async () => {
    let entered!: () => void;
    const handlerEntered = new Promise<void>((resolve) => {
      entered = resolve;
    });
    const server = new Server({
      port: 0,
      host: "127.0.0.1",
      drainTimeoutMs: 0,
      routes: {
        "/wait": async () => {
          entered();
          await new Promise<void>(() => {});
          return new Response("unreachable");
        },
      },
    });
    const running = server.start();
    let requestOutcome: Promise<Response | Error> | undefined;
    try {
      const port = await server.ready;
      requestOutcome = fetch(`http://127.0.0.1:${port}/wait`).then(
        (response) => response,
        (error: unknown) => error as Error,
      );
      await handlerEntered;

      const started = Date.now();
      await server.stop();
      expect(Date.now() - started).toBeLessThan(500);
      await running;
      expect(server.listening).toBe(false);

      const outcome = await requestOutcome;
      if (outcome instanceof globalThis.Response) {
        expect(outcome.status).not.toBe(200);
      } else {
        expect(outcome).toBeInstanceOf(Error);
      }
    } finally {
      await server.stop();
      await running;
    }
  });
  test("aborts c.signal when the HTTP client disconnects before the handler responds", async () => {
    let entered!: () => void;
    let aborted!: () => void;
    const handlerEntered = new Promise<void>((resolve) => {
      entered = resolve;
    });
    const signalAborted = new Promise<void>((resolve) => {
      aborted = resolve;
    });
    let observedAbort = false;
    const server = new Server({
      port: 0,
      host: "127.0.0.1",
      routes: {
        "/wait": async (c) => {
          c.signal.addEventListener(
            "abort",
            () => {
              observedAbort = true;
              aborted();
            },
            { once: true },
          );
          entered();
          await new Promise<void>((resolve) =>
            c.signal.addEventListener("abort", () => resolve(), { once: true }),
          );
          return c.text("late");
        },
      },
    });
    const running = server.start();
    try {
      const port = await server.ready;
      const controller = new AbortController();
      const request = fetch("http://127.0.0.1:" + port + "/wait", { signal: controller.signal });
      await handlerEntered;
      controller.abort();
      await expect(request).rejects.toThrow();
      await Promise.race([
        signalAborted,
        new Promise<never>((_, reject) =>
          setTimeout(() => reject(new Error("framework signal was not aborted")), 1000),
        ),
      ]);
      expect(observedAbort).toBe(true);
    } finally {
      await server.stop();
      await running;
    }
  });
});
