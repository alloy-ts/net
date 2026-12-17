import { describe, expect, test } from "vite-plus/test";
import { Server, net } from "./main.ts";

describe("built-in middleware (net namespace)", () => {
  test("cors preflight and actual, secure headers, request id", async () => {
    const server = new Server();
    server.use("/*", net.cors({ origin: "https://example.com", maxAge: 600 }));
    server.use("/*", net.secureHeaders());
    server.use("/*", net.requestId());
    server.get("/hello", (c) => c.text("hello"));

    const preflight = await server.request("/hello", {
      method: "OPTIONS",
      headers: {
        origin: "https://example.com",
        "access-control-request-method": "GET",
      },
    });
    expect(preflight.status).toBe(204);
    expect(preflight.headers.get("access-control-allow-origin")).toBe(
      "https://example.com",
    );
    expect(preflight.headers.get("access-control-max-age")).toBe("600");

    const actual = await server.request("/hello", {
      headers: { origin: "https://example.com" },
    });
    expect(actual.status).toBe(200);
    expect(await actual.text()).toBe("hello");
    expect(actual.headers.get("access-control-allow-origin")).toBe(
      "https://example.com",
    );
    expect(actual.headers.get("x-content-type-options")).toBe("nosniff");
    expect(actual.headers.get("x-request-id")).toMatch(/^req-\d+$/);
  });

  test("etag 304 and bearer auth", async () => {
    const server = new Server();
    server.use("/*", net.bearerAuth("token-123"));
    server.use("/*", net.etag());
    server.get("/hello", (c) => c.text("hello"));

    const denied = await server.request("/hello");
    expect(denied.status).toBe(401);

    const auth = { authorization: "Bearer token-123" };
    const first = await server.request("/hello", { headers: auth });
    expect(first.status).toBe(200);
    const tag = first.headers.get("etag");
    expect(tag).toBeTruthy();

    const second = await server.request("/hello", {
      headers: { ...auth, "if-none-match": tag! },
    });
    expect(second.status).toBe(304);
  });

  test("body limit returns 413", async () => {
    const server = new Server();
    server.use("/*", net.bodyLimit(4));
    server.post("/hello", (c) => c.text("posted", 201));
    const big = await server.request("/hello", {
      method: "POST",
      body: "12345",
    });
    expect(big.status).toBe(413);
    const small = await server.request("/hello", {
      method: "POST",
      body: "1234",
    });
    expect(small.status).toBe(201);
  });

  test("logger sink receives entry and exit lines", async () => {
    const lines: string[] = [];
    const server = new Server();
    server.use(
      "/*",
      net.logger((line: string) => {
        lines.push(line);
      }),
    );
    server.get("/hello", (c) => c.text("hello"));
    const response = await server.request("/hello");
    expect(response.status).toBe(200);
    // Logger sink is a threadsafe call: allow it to flush.
    await new Promise((resolve) => setTimeout(resolve, 20));
    expect(lines).toEqual(["<-- GET /hello", "--> GET /hello 200"]);
  });
});
