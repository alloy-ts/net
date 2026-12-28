import { describe, expect, test } from "vite-plus/test";
import { Server, Stack, Response, net } from "./main.ts";
import { createConnection } from "node:net";

function rawRequest(port: number, method: string, path: string): Promise<string> {
  return new Promise((resolve, reject) => {
    const socket = createConnection({ host: "127.0.0.1", port });
    let response = "";
    socket.setEncoding("utf8");
    socket.on("connect", () => {
      socket.write(
        `${method} ${path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n`,
      );
    });
    socket.on("data", (chunk: string) => {
      response += chunk;
    });
    socket.on("end", () => resolve(response));
    socket.on("error", reject);
  });
}

describe("HTTP wire conformance regressions", () => {
  test("malformed raw path escapes return 400 before route matching", async () => {
    const server = new Server({
      port: 0,
      host: "127.0.0.1",
      routes: { "/bad": () => new Response("matched") },
    });
    const port = await server.listen();
    try {
      const response = await rawRequest(port, "GET", "/bad%GG");
      expect(response.split("\r\n", 1)[0]).toMatch(/ 400 /);
    } finally {
      await server.stop();
    }
  });

  test("HEAD preserves explicit Content-Length but never synthesizes it", async () => {
    const server = new Server({
      port: 0,
      host: "127.0.0.1",
      routes: {
        "/head": () => new Response("payload"),
        "/head-explicit": () =>
          new Response("payload", { headers: { "content-length": "7" } }),
        "/get-explicit": () =>
          new Response("payload", { headers: { "content-length": "7" } }),
      },
    });
    const port = await server.listen();
    try {
      const implicit = (await rawRequest(port, "HEAD", "/head")).toLowerCase();
      expect(implicit.split("\r\n\r\n", 1)[0]).not.toMatch(/\r\ncontent-length:/);
      const explicit = (await rawRequest(port, "HEAD", "/head-explicit")).toLowerCase();
      expect(explicit.split("\r\n\r\n", 1)[0]).toMatch(/\r\ncontent-length: 7(?:\r\n|$)/);
      const get = (await rawRequest(port, "GET", "/get-explicit")).toLowerCase();
      expect(get.split("\r\n\r\n", 1)[0]).toMatch(/\r\ncontent-length: 7(?:\r\n|$)/);
    } finally {
      await server.stop();
    }
  });

  test("credentialed CORS fails closed without an explicit origin allowlist", async () => {
    const stack = new Stack();
    stack.use("/*", net.cors({ allowCredentials: true }));
    stack.get("/hello", (c) => c.text("hello"));

    const actual = await stack.request("/hello", {
      headers: { origin: "https://attacker.example" },
    });
    expect(actual.headers.get("access-control-allow-origin")).toBeNull();
    expect(actual.headers.get("access-control-allow-credentials")).toBeNull();

    const preflight = await stack.request("/hello", {
      method: "OPTIONS",
      headers: {
        origin: "https://attacker.example",
        "access-control-request-method": "GET",
      },
    });
    expect(preflight.headers.get("access-control-allow-origin")).toBeNull();
    expect(preflight.headers.get("access-control-allow-credentials")).toBeNull();
  });

  test("replaceStack is exposed and publishes a complete new generation", async () => {
    const server = new Server({
      port: 0,
      host: "127.0.0.1",
      routes: { "/old": () => new Response("old") },
    });
    const version = server.replaceStack(
      new Stack({ routes: { "/new": () => new Response("new") } }),
    );
    expect(version > 0n).toBe(true);
    const port = await server.listen();
    try {
      const base = `http://127.0.0.1:${port}`;
      expect(await (await globalThis.fetch(`${base}/new`)).text()).toBe("new");
      expect((await globalThis.fetch(`${base}/old`)).status).toBe(404);
    } finally {
      await server.stop();
    }
  });
});
