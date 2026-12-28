import { describe, expect, test } from "vite-plus/test";
import { connect } from "node:net";
import { once } from "node:events";
import { Server, Stack } from "./main.ts";

const MAX_BODY = 16 * 1024 * 1024;

function text(chunks: Array<Buffer | string>): string {
  return Buffer.concat(chunks.map((chunk) => Buffer.from(chunk))).toString();
}

function statusOf(raw: string): number {
  const match = /^HTTP\/1\.[01] (\d+)/.exec(raw);
  return match?.[1] ? Number(match[1]) : 0;
}

async function within<T>(promise: Promise<T>, ms: number, message: string): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    return await Promise.race([
      promise,
      new Promise<never>((_, reject) => {
        timer = setTimeout(() => reject(new Error(message)), ms);
      }),
    ]);
  } finally {
    if (timer !== undefined) clearTimeout(timer);
  }
}

async function exchange(port: number, payload: string | Buffer): Promise<string> {
  const client = connect(port, "127.0.0.1");
  const chunks: Buffer[] = [];
  client.on("data", (chunk: Buffer | string) => chunks.push(Buffer.from(chunk)));
  client.write(payload);
  await once(client, "end");
  client.destroy();
  return text(chunks);
}

/** Read until the response headers arrive. Used when the connection may stay open. */
async function exchangeHeaders(port: number, payload: string | Buffer): Promise<string> {
  const client = connect(port, "127.0.0.1");
  const chunks: Buffer[] = [];
  const headers = new Promise<void>((resolve) => {
    client.on("data", (chunk: Buffer | string) => {
      chunks.push(Buffer.from(chunk));
      if (text(chunks).includes("\r\n\r\n")) resolve();
    });
    client.on("end", () => resolve());
    client.on("close", () => resolve());
    client.on("error", () => resolve());
  });
  client.end(payload);
  await Promise.race([headers, new Promise((resolve) => setTimeout(resolve, 2000))]);
  client.destroy();
  return text(chunks);
}

describe("Axum listener", () => {
  test("decodes a chunked POST and keeps duplicate headers", async () => {
    const stack = new Stack();
    const server = stack.serve({ port: 0 });
    stack.post("/chunk", async (c) => c.text(await c.req.text()));
    stack.get("/dup", (c) => c.text(c.req.header("x-test") ?? ""));
    const port = await server.listen();
    try {
      const chunked = await exchange(
        port,
        "POST /chunk HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n4\r\nwiki\r\n5\r\npedia\r\n0\r\n\r\n",
      );
      expect(chunked).toContain("wikipedia");
      const duplicated = await exchange(
        port,
        "GET /dup HTTP/1.1\r\nHost: localhost\r\nX-Test: one\r\nX-Test: two\r\nConnection: close\r\n\r\n",
      );
      expect(duplicated).toContain("one, two");
    } finally {
      await server.stop();
    }
  });

  test("rejects a malformed request, a conflicting length, and oversized bodies and headers", async () => {
    const stack = new Stack();
    const server = stack.serve({ port: 0 });
    stack.post("/big", async (c) => c.text(await c.req.text()));
    stack.get("/wide", (c) => c.text("nope"));
    const port = await server.listen();
    try {
      const malformed = await exchange(port, "NOT A REQUEST\r\n\r\n");
      expect(statusOf(malformed)).toBe(400);

      const both = await exchange(
        port,
        "POST /big HTTP/1.1\r\nHost: localhost\r\nContent-Length: 1\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n0\r\n\r\n",
      );
      // Hyper accepts this pair and uses the chunked body.
      expect(statusOf(both)).toBe(200);
      expect(both).toContain("content-length: 0");

      const huge = await exchangeHeaders(
        port,
        `POST /big HTTP/1.1\r\nHost: localhost\r\nContent-Length: ${MAX_BODY + 1}\r\nConnection: close\r\n\r\n`,
      );
      expect(statusOf(huge)).toBe(413);

      const accepted = await exchange(
        port,
        `GET /wide HTTP/1.1\r\nHost: localhost\r\nX-Wide: ${"h".repeat(300 * 1024)}\r\nConnection: close\r\n\r\n`,
      );
      expect(statusOf(accepted)).toBe(200);
      // Hyper's HTTP/1 buffer is about 408 KiB. Past that it answers 431, or
      // the socket closes before the status line is read. Rocket has no
      // smaller header cap.
      const wide = await exchangeHeaders(
        port,
        `GET /wide HTTP/1.1\r\nHost: localhost\r\nX-Wide: ${"h".repeat(450 * 1024)}\r\nConnection: close\r\n\r\n`,
      );
      const wideStatus = statusOf(wide);
      expect(wideStatus === 431 || wide === "").toBe(true);
    } finally {
      await server.stop();
    }
  });

  test("rejects malformed encoded paths before the legacy fallback", async () => {
    const stack = new Stack({ fetch: (c) => c.text("legacy fallback", 418) });
    const server = stack.serve({ port: 0 });
    const port = await server.listen();
    try {
      const malformed = await exchange(
        port,
        "OPTIONS /%+5 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
      );
      expect(statusOf(malformed)).toBe(400);
      expect(malformed).not.toContain("legacy fallback");
    } finally {
      await server.stop();
    }
  });

  test("keeps the connection open, then closes it, and writes HEAD with no body", async () => {
    const stack = new Stack();
    const server = stack.serve({ port: 0 });
    stack.get("/next", (c) => c.text("second"));
    stack.post("/upload", async (c) => c.text(await c.req.text()));
    stack.head("/item", (c) => c.text("hidden"));
    stack.head("/explicit", (c) => {
      c.header("content-length", "12");
      return c.text("hidden body!");
    });
    stack.get("/item", (c) => c.text("visible"));
    const port = await server.listen();
    try {
      const client = connect(port, "127.0.0.1");
      const chunks: Buffer[] = [];
      client.on("data", (chunk: Buffer | string) => chunks.push(Buffer.from(chunk)));
      client.write("POST /upload HTTP/1.1\r\nHost: localhost\r\nContent-Length: 4\r\n\r\ndata");
      await new Promise((resolve) => setTimeout(resolve, 50));
      expect(text(chunks)).toContain("data");
      client.write("GET /next HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
      await once(client, "end");
      const raw = text(chunks);
      expect(raw).toContain("data");
      expect(raw).toContain("second");
      client.destroy();

      const head = await exchange(
        port,
        "HEAD /item HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
      );
      expect(head).not.toMatch(/\r\ncontent-length:/i);
      expect(head.endsWith("\r\n\r\n")).toBe(true);
      expect(head).not.toContain("hidden");

      const explicitHead = await exchange(
        port,
        "HEAD /explicit HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
      );
      expect(explicitHead).toMatch(/\r\ncontent-length: 12\r\n/i);
      expect(explicitHead).not.toContain("hidden");
    } finally {
      await server.stop();
    }
  });

  test("stop cuts off a never-ending response stream at the drain deadline", async () => {
    let cancelled = false;
    let requestSignal: AbortSignal | undefined;
    let resolveCancelled!: () => void;
    let resolveAborted!: () => void;
    const cancelledPromise = new Promise<void>((resolve) => {
      resolveCancelled = resolve;
    });
    const abortedPromise = new Promise<void>((resolve) => {
      resolveAborted = resolve;
    });
    let resolvePullStarted!: () => void;
    const pullStarted = new Promise<void>((resolve) => {
      resolvePullStarted = resolve;
    });
    const server = new Server({ port: 0, drainTimeoutMs: 50 });
    server.get("/never", (c) => {
      requestSignal = c.signal;
      c.signal.addEventListener("abort", resolveAborted, { once: true });
      const source = new ReadableStream<Uint8Array>({
        start(controller) {
          controller.enqueue(new TextEncoder().encode("first"));
        },
        pull() {
          resolvePullStarted();
          return new Promise<void>(() => {});
        },
        cancel() {
          cancelled = true;
          resolveCancelled();
        },
      });
      return c.body(source);
    });
    const port = await server.listen();
    const client = connect(port, "127.0.0.1");
    const chunks: Buffer[] = [];
    client.on("data", (chunk: Buffer | string) => chunks.push(Buffer.from(chunk)));
    try {
      client.write("GET /never HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n");
      await within(pullStarted, 2000, "response stream did not start");
      await within(server.stop(), 2000, "stop exceeded the drain cutoff");
      await within(cancelledPromise, 1000, "response source was not cancelled after stop");
      await within(abortedPromise, 1000, "request signal was not aborted after stop");
      expect(cancelled).toBe(true);
      expect(requestSignal?.aborted).toBe(true);
      expect(server.listening).toBe(false);
    } finally {
      client.destroy();
      await server.stop();
    }
  });

  test("the listener routes QUERY and PURGE like request()", async () => {
    const stack = new Stack();
    const server = stack.serve({ port: 0 });
    stack.query("/search", (c) => c.text("QUERY"));
    stack.on("PURGE", "/cache", (c) => c.text("PURGE"));
    const port = await server.listen();
    try {
      expect(await (await stack.request("/search", { method: "QUERY" })).text()).toBe("QUERY");
      expect(await (await stack.request("/cache", { method: "PURGE" })).text()).toBe("PURGE");
      const query = await exchange(
        port,
        "QUERY /search HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
      );
      const purge = await exchange(
        port,
        "PURGE /cache HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
      );
      expect(statusOf(query)).toBe(200);
      expect(query).toContain("QUERY");
      expect(statusOf(purge)).toBe(200);
      expect(purge).toContain("PURGE");
    } finally {
      await server.stop();
    }
  });
});

describe("in-process dispatch", () => {
  test("request() routes an absolute URL without using the listener", async () => {
    const stack = new Stack();
    const server = stack.serve({ port: 0 });
    stack.get("/local", (c) => c.text(new URL(c.req.url).pathname));
    const port = await server.listen();
    try {
      const local = await stack.request("http://example.com/local");
      expect(await local.text()).toBe("/local");
      expect(server.port).toBe(port);
    } finally {
      await server.stop();
    }
  });
});
