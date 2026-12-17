import { describe, expect, test } from "vite-plus/test";
import { Server } from "./main.ts";

const hang = () => new Promise<never>(() => {});

describe("handler timeout", () => {
  test("hung handler returns 504 via request(), fast handler unaffected", async () => {
    const server = new Server({ timeoutMs: 30 });
    server.get("/hang", hang);
    server.get("/fast", (c) => c.text("ok"));
    server.get("/slow", async (c) => {
      await new Promise((resolve) => setTimeout(resolve, 10));
      return c.text("slow ok");
    });

    const started = Date.now();
    const timedOut = await server.request("/hang");
    expect(timedOut.status).toBe(504);
    expect(await timedOut.text()).toBe("Gateway Timeout");
    expect(Date.now() - started).toBeLessThan(2000);

    expect((await server.request("/fast")).status).toBe(200);
    const slow = await server.request("/slow");
    expect(slow.status).toBe(200);
    expect(await slow.text()).toBe("slow ok");
  });

  test("hung downstream behind middleware and hung legacy fetch return 504", async () => {
    const server = new Server({ timeout: 30 });
    server.use("/app/*", async (_c, next) => {
      await next();
    });
    server.get("/app/hang", hang);
    expect((await server.request("/app/hang")).status).toBe(504);

    const legacy = new Server({
      timeoutMs: 30,
      fetch: () => hang(),
    });
    expect((await legacy.request("/anything")).status).toBe(504);
  });

  test("late handler resolution after timeout does not break later requests", async () => {
    const server = new Server({ timeoutMs: 30 });
    server.get("/late", async (c) => {
      await new Promise((resolve) => setTimeout(resolve, 120));
      return c.text("late");
    });
    server.get("/fast", (c) => c.text("ok"));
    expect((await server.request("/late")).status).toBe(504);
    await new Promise((resolve) => setTimeout(resolve, 200));
    const fast = await server.request("/fast");
    expect(fast.status).toBe(200);
    expect(await fast.text()).toBe("ok");
  });

  test("no timeout by default: a slow handler completes", async () => {
    const server = new Server();
    server.get("/slow", async (c) => {
      await new Promise((resolve) => setTimeout(resolve, 60));
      return c.text("done");
    });
    const response = await server.request("/slow");
    expect(response.status).toBe(200);
    expect(await response.text()).toBe("done");
  });

  test("hung handler returns 504 over real HTTP and the listener keeps serving", async () => {
    const server = new Server({ port: 0, timeoutMs: 30 });
    server.get("/hang", hang);
    server.get("/fast", (c) => c.text("ok"));
    const port = await server.start();
    try {
      const timedOut = await fetch(`http://127.0.0.1:${port}/hang`);
      expect(timedOut.status).toBe(504);
      expect(await timedOut.text()).toBe("Gateway Timeout");
      const fast = await fetch(`http://127.0.0.1:${port}/fast`);
      expect(fast.status).toBe(200);
      expect(await fast.text()).toBe("ok");
    } finally {
      await server.stop();
    }
  });
});
