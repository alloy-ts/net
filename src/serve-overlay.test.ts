import { describe, expect, test } from "vite-plus/test";
import { Server, Stack, createServer, net, serve } from "./main.ts";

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
        "/users/:id": (request) => new Response(request.params.id),
        "/status": new Response("OK"),
        "/posts": {
          GET: () => new Response("list"),
          POST: async (request) => new Response(`created:${await request.text()}`),
        },
        "/boom": () => {
          throw new Error("boom");
        },
      },
      fetch: (request) => new Response(`fallback:${new URL(request.url).pathname}`, { status: 404 }),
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
    } finally {
      await server.stop();
    }
    expect(server.listening).toBe(false);
  });

  test("namespace surface and unsupported options throw", () => {
    expect((net as Record<string, unknown>).serve).toBe(serve);
    expect((net as Record<string, unknown>).createServer).toBe(createServer);
    expect(() => serve({ websocket: {} } as never)).toThrow(/websocket/);
    expect(() => serve({ idleTimeout: 10 } as never)).toThrow(/idleTimeout/);
  });
});

describe("createServer", () => {
  test("stack form: not listening until listen(port, host), then stop", async () => {
    const stack = new Stack();
    stack.get("/ping", (c) => c.text("pong"));
    const server = createServer(stack);
    expect(server.listening).toBe(false);
    const port = await server.listen(0, "127.0.0.1");
    try {
      expect(server.listening).toBe(true);
      expect(await (await fetch(`http://127.0.0.1:${port}/ping`)).text()).toBe("pong");
      // Routes registered after createServer still dispatch.
      stack.get("/late", (c) => c.text("late"));
      expect(await (await fetch(`http://127.0.0.1:${port}/late`)).text()).toBe("late");
    } finally {
      await server.close();
    }
    expect(server.listening).toBe(false);
  });

  test("handler form: single fetch-style handler", async () => {
    const server = createServer(
      (request) => new Response(`${request.method} ${new URL(request.url).pathname}`),
    );
    const port = await server.listen({ port: 0 });
    try {
      expect(await (await fetch(`http://127.0.0.1:${port}/anything`)).text()).toBe(
        "GET /anything",
      );
    } finally {
      await server.stop();
    }
  });
});
