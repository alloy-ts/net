import { describe, expect, test } from "vite-plus/test";
import { Client, Stack, net } from "./main.ts";

describe("Client (stack over transport)", () => {
  test("calls an in-process stack through middleware", async () => {
    const stack = new Stack();
    stack.get("/ping", (c) => c.text("pong"));
    stack.get("/me", (c) => c.text(c.req.header("authorization") ?? "none"));
    const lines: string[] = [];
    const client = new Client({
      baseUrl: "http://local",
      fetch: (input, init) => stack.request(input, init),
      middleware: [
        net.logger((line: string) => lines.push(line)),
        async (c, next) => {
          // Auth injection: rewrite via a fresh request is not possible
          // on Context, so assert through header set on response leg.
          await next();
          c.header("x-client", "1");
        },
      ],
    });
    const ping = await client.get("/ping");
    expect(ping.status).toBe(200);
    expect(await ping.text()).toBe("pong");
    expect(ping.headers.get("x-client")).toBe("1");
    const me = await client.get("/me", {
      headers: { authorization: "Bearer token-123" },
    });
    expect(await me.text()).toBe("Bearer token-123");
    expect(lines.length).toBeGreaterThan(0);
  });

  test("calls a local listener with streaming response body", async () => {
    const stack = new Stack();
    stack.get("/stream", (c) =>
      c.body(
        new ReadableStream({
          start(controller) {
            controller.enqueue(new TextEncoder().encode("chunk-1"));
            controller.enqueue(new TextEncoder().encode("chunk-2"));
            controller.close();
          },
        }),
      ),
    );
    const server = stack.serve({ port: 0 });
    const port = await server.listen();
    try {
      const client = new Client({ baseUrl: `http://127.0.0.1:${port}` });
      const response = await client.get("/stream");
      expect(response.status).toBe(200);
      expect(await response.text()).toBe("chunk-1chunk-2");
      const posted = await client.post("/stream", "x");
      expect(posted.status).toBe(405); // path matches, method does not
    } finally {
      await server.stop();
    }
  });
});
