import { describe, expect, test } from "vite-plus/test";
import { Stack } from "./main.ts";

const hang = () => new Promise<never>(() => {});

describe("handler timeout", () => {
  test("hung handler returns 504 via request(), fast handler unaffected", async () => {
    let timedOutSignal: AbortSignal | undefined;
    const stack = new Stack({ timeoutMs: 30 });
    stack.get("/hang", (c) => {
      timedOutSignal = c.signal;
      return hang();
    });
    stack.get("/fast", (c) => c.text("ok"));
    stack.get("/slow", async (c) => {
      await new Promise((resolve) => setTimeout(resolve, 10));
      return c.text("slow ok");
    });

    const started = Date.now();
    const timedOut = await stack.request("/hang");
    expect(timedOut.status).toBe(504);
    expect(await timedOut.text()).toBe("Gateway Timeout");
    expect(Date.now() - started).toBeLessThan(2000);
    await new Promise((resolve) => setTimeout(resolve, 20));
    expect(timedOutSignal?.aborted).toBe(true);

    expect((await stack.request("/fast")).status).toBe(200);
    const slow = await stack.request("/slow");
    expect(slow.status).toBe(200);
    expect(await slow.text()).toBe("slow ok");
  });

  test("hung downstream behind middleware and hung legacy fetch return 504", async () => {
    const stack = new Stack({ timeout: 30 });
    stack.use("/app/*", async (_c, next) => {
      await next();
    });
    stack.get("/app/hang", hang);
    expect((await stack.request("/app/hang")).status).toBe(504);

    const legacy = new Stack({
      timeoutMs: 30,
      fetch: () => hang(),
    });
    expect((await legacy.request("/anything")).status).toBe(504);
  });

  test("late handler resolution after timeout does not break later requests", async () => {
    const stack = new Stack({ timeoutMs: 30 });
    stack.get("/late", async (c) => {
      await new Promise((resolve) => setTimeout(resolve, 120));
      return c.text("late");
    });
    stack.get("/fast", (c) => c.text("ok"));
    expect((await stack.request("/late")).status).toBe(504);
    await new Promise((resolve) => setTimeout(resolve, 200));
    const fast = await stack.request("/fast");
    expect(fast.status).toBe(200);
    expect(await fast.text()).toBe("ok");
  });

  test("no timeout by default: a slow handler completes", async () => {
    const stack = new Stack();
    stack.get("/slow", async (c) => {
      await new Promise((resolve) => setTimeout(resolve, 60));
      return c.text("done");
    });
    const response = await stack.request("/slow");
    expect(response.status).toBe(200);
    expect(await response.text()).toBe("done");
  });

  test("successful dispatch clears its deadline timer", async () => {
    let signal: AbortSignal | undefined;
    const stack = new Stack({ timeoutMs: 40 });
    stack.get("/fast", (c) => {
      signal = c.signal;
      return c.text("ok");
    });
    const response = await stack.request("/fast");
    expect(await response.text()).toBe("ok");
    await new Promise((resolve) => setTimeout(resolve, 100));
    expect(signal?.aborted).toBe(false);
  });

  test("hung handler returns 504 over real HTTP and the listener keeps serving", async () => {
    const stack = new Stack({ timeoutMs: 30 });
    const server = stack.serve({ port: 0 });
    stack.get("/hang", hang);
    stack.get("/fast", (c) => c.text("ok"));
    const port = await server.listen();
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
