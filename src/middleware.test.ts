import { describe, expect, test } from "vite-plus/test";
import { Stack, net } from "./main.ts";

describe("built-in middleware (net namespace)", () => {
  test("cors preflight and actual, secure headers, request id", async () => {
    const stack = new Stack();
    stack.use("/*", net.cors({ origin: "https://example.com", maxAge: 600 }));
    stack.use("/*", net.secureHeaders());
    stack.use("/*", net.requestId());
    stack.get("/hello", (c) => c.text("hello"));

    const preflight = await stack.request("/hello", {
      method: "OPTIONS",
      headers: {
        origin: "https://example.com",
        "access-control-request-method": "GET",
      },
    });
    expect(preflight.status).toBe(204);
    expect(preflight.headers.get("access-control-allow-origin")).toBe("https://example.com");
    expect(preflight.headers.get("access-control-max-age")).toBe("600");

    const actual = await stack.request("/hello", {
      headers: { origin: "https://example.com" },
    });
    expect(actual.status).toBe(200);
    expect(await actual.text()).toBe("hello");
    expect(actual.headers.get("access-control-allow-origin")).toBe("https://example.com");
    expect(actual.headers.get("x-content-type-options")).toBe("nosniff");
    expect(actual.headers.get("x-request-id")).toMatch(/^req-\d+$/);
  });

  test("credentialed CORS rejects missing and wildcard origin configs at construction", () => {
    expect(() => net.cors({ allowCredentials: true })).toThrow(/explicit non-wildcard origin/);
    expect(() => net.cors({ origin: "*", allowCredentials: true })).toThrow(
      /explicit non-wildcard origin/,
    );
    expect(() =>
      net.cors({
        origin: ["https://trusted.example", "*"],
        allowCredentials: true,
      }),
    ).toThrow(/explicit non-wildcard origin/);
  });

  test("credentialed CORS reflects only an explicitly allowed origin", async () => {
    const stack = new Stack();
    stack.use("/*", net.cors({ origin: "https://trusted.example", allowCredentials: true }));
    stack.get("/hello", (c) => c.text("hello"));
    const allowed = await stack.request("/hello", {
      headers: { origin: "https://trusted.example" },
    });
    expect(allowed.headers.get("access-control-allow-origin")).toBe("https://trusted.example");
    expect(allowed.headers.get("access-control-allow-credentials")).toBe("true");
    const denied = await stack.request("/hello", {
      headers: { origin: "https://evil.example" },
    });
    expect(denied.headers.get("access-control-allow-origin")).toBeNull();
    expect(denied.headers.get("access-control-allow-credentials")).toBeNull();
  });

  test("etag 304 and bearer auth", async () => {
    const stack = new Stack();
    stack.use("/*", net.bearerAuth("token-123"));
    stack.use("/*", net.etag());
    stack.get("/hello", (c) => c.text("hello"));

    const denied = await stack.request("/hello");
    expect(denied.status).toBe(401);

    const auth = { authorization: "Bearer token-123" };
    const first = await stack.request("/hello", { headers: auth });
    expect(first.status).toBe(200);
    const tag = first.headers.get("etag");
    expect(tag).toBeTruthy();

    const second = await stack.request("/hello", {
      headers: { ...auth, "if-none-match": tag! },
    });
    expect(second.status).toBe(304);
  });

  test("body limit returns 413", async () => {
    const stack = new Stack();
    stack.use("/*", net.bodyLimit(4));
    stack.post("/hello", (c) => c.text("posted", 201));
    const big = await stack.request("/hello", {
      method: "POST",
      body: "12345",
    });
    expect(big.status).toBe(413);
    const small = await stack.request("/hello", {
      method: "POST",
      body: "1234",
    });
    expect(small.status).toBe(201);
  });

  test("logger sink receives entry and exit lines", async () => {
    const lines: string[] = [];
    const stack = new Stack();
    stack.use(
      "/*",
      net.logger((line: string) => {
        lines.push(line);
      }),
    );
    stack.get("/hello", (c) => c.text("hello"));
    const response = await stack.request("/hello");
    expect(response.status).toBe(200);
    // Logger sink is a threadsafe call: allow it to flush.
    await new Promise((resolve) => setTimeout(resolve, 20));
    expect(lines).toEqual(["<-- GET /hello", "--> GET /hello 200"]);
  });
});
