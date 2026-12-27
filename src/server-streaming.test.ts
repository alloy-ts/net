import { describe, expect, test } from "vite-plus/test";
import { connect } from "node:net";
import { once } from "node:events";
import { Stack, streamSSE } from "./main.ts";

/** A body that arrives in pieces. */
function pieces(count: number, text: string): ReadableStream<Uint8Array> {
  const encoder = new TextEncoder();
  let index = 0;
  return new ReadableStream<Uint8Array>({
    pull(controller) {
      if (index >= count) {
        controller.close();
        return;
      }
      index += 1;
      controller.enqueue(encoder.encode(text));
    },
  });
}

async function readAll(stream: ReadableStream<Uint8Array>): Promise<string> {
  const reader = stream.getReader();
  const decoder = new TextDecoder();
  let out = "";
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    out += decoder.decode(value, { stream: true });
  }
  return out + decoder.decode();
}

describe("streamed bodies", () => {
  test("c.body(stream) gives a response whose body is a ReadableStream", async () => {
    const stack = new Stack();
    stack.get("/stream", (c) => c.body(pieces(3, "chunk")));
    const response = await stack.request("/stream");
    expect(response.status).toBe(200);
    expect(response.body).toBeInstanceOf(ReadableStream);
    expect(await readAll(response.body as ReadableStream<Uint8Array>)).toBe(
      "chunkchunkchunk",
    );
  });

  test("a Response with a ReadableStream body is adopted, not buffered", async () => {
    const stack = new Stack();
    stack.get("/stream", () => new Response(pieces(2, "abc")));
    const response = await stack.request("/stream");
    expect(response.status).toBe(200);
    expect(response.body).toBeInstanceOf(ReadableStream);
    expect(await readAll(response.body as ReadableStream<Uint8Array>)).toBe("abcabc");
  });

  test("the listener writes a streamed body as chunks", async () => {
    const stack = new Stack();
    const server = stack.serve({ port: 0 });
    stack.get("/stream", (c) => c.body(pieces(4, "xy")));
    const port = await server.listen();
    try {
      const client = connect(port, "127.0.0.1");
      const chunks: Buffer[] = [];
      client.on("data", (chunk: Buffer) => chunks.push(chunk));
      client.write(
        "GET /stream HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
      );
      await once(client, "end");
      client.destroy();
      const raw = Buffer.concat(chunks).toString();
      expect(raw).toContain("HTTP/1.1 200");
      // The body is chunked: it is written as it is produced, not as one
      // buffered blob.
      expect(raw.toLowerCase()).toContain("transfer-encoding: chunked");
      // Chunked framing puts the pieces apart; the payload is still
      // there, four times over.
      expect(raw.match(/xy/g)?.length).toBe(4);
    } finally {
      await server.stop();
    }
  });

  test("a streamed request body reaches the handler", async () => {
    const stack = new Stack();
    const server = stack.serve({ port: 0 });
    stack.post("/echo", async (c) => c.text(await c.req.text()));
    const port = await server.listen();
    try {
      const response = await fetch(`http://127.0.0.1:${port}/echo`, {
        method: "POST",
        body: pieces(2, "ping"),
        duplex: "half",
      } as RequestInit);
      expect(response.status).toBe(200);
      expect(await response.text()).toBe("pingping");
    } finally {
      await server.stop();
    }
  });

  test("streamSSE frames events the way the core does", async () => {
    const stack = new Stack();
    stack.get("/sse", (c) =>
      streamSSE(c, async (stream) => {
        await stream.writeSSE({ data: "one", event: "tick", id: "1", retry: 1000 });
        await stream.writeSSE({ data: "two" });
        await stream.heartbeat();
      }),
    );
    const response = await stack.request("/sse");
    expect(response.status).toBe(200);
    expect(response.headers.get("content-type")).toContain("text/event-stream");
    const body = await readAll(response.body as ReadableStream<Uint8Array>);
    expect(body).toContain("id: 1\nevent: tick\nretry: 1000\ndata: one\n\n");
    expect(body).toContain("data: two\n\n");
    expect(body).toContain(": heartbeat\n\n");
  });

  test("stop drains an in-flight response before resolving", async () => {
    let entered!: () => void;
    const started = new Promise<void>((resolve) => { entered = resolve; });
    let release!: () => void;
    const gate = new Promise<void>((resolve) => { release = resolve; });
    const stack = new Stack();
    stack.get("/drain", async (c) => {
      entered();
      await gate;
      return c.text("drained");
    });
    const server = stack.serve({ port: 0 });
    const port = await server.listen();
    const responsePromise = fetch(`http://127.0.0.1:${port}/drain`);
    await started;
    let stopped = false;
    const stopPromise = server.stop().then(() => { stopped = true; });
    await new Promise((resolve) => setTimeout(resolve, 20));
    expect(stopped).toBe(false);
    release();
    const response = await responsePromise;
    expect(await response.text()).toBe("drained");
    await stopPromise;
    expect(stopped).toBe(true);
  });

  test("HEAD cancels a response stream without pulling it", async () => {
    let pulls = 0;
    let cancels = 0;
    const source = new ReadableStream<Uint8Array>(
      {
        pull() {
          pulls += 1;
        },
        cancel() {
          cancels += 1;
        },
      },
      { highWaterMark: 0 },
    );
    const stack = new Stack();
    stack.head("/head", () => new Response(source));
    const response = await stack.request("/head", { method: "HEAD" });
    expect(response.status).toBe(200);
    expect(response.body).toBeNull();
    await new Promise((resolve) => setTimeout(resolve, 20));
    expect(pulls).toBe(0);
    expect(cancels).toBe(1);
  });

  test("HEAD fallback suppresses streaming GET without aborting c.signal or inventing length", async () => {
    let pulls = 0;
    let cancels = 0;
    let signal: AbortSignal | undefined;
    const stack = new Stack();
    stack.get("/head-stream", (c) => {
      signal = c.signal;
      return new Response(new ReadableStream<Uint8Array>({
        pull() { pulls++; },
        cancel() { cancels++; },
      }, { highWaterMark: 0 }));
    });
    const server = stack.serve({ port: 0 });
    const port = await server.listen();
    try {
      const response = await fetch(`http://127.0.0.1:${port}/head-stream`, { method: "HEAD" });
      expect(response.status).toBe(200);
      expect(response.headers.get("content-length")).toBeNull();
      expect(await response.text()).toBe("");
      await new Promise((resolve) => setTimeout(resolve, 20));
      expect(pulls).toBe(0);
      expect(cancels).toBe(1);
      expect(signal?.aborted).toBe(false);
    } finally {
      await server.stop();
    }
  });

  test("HTTP client disconnect cancels the source and aborts c.signal", async () => {
    let cancelled = false;
    let requestSignal: AbortSignal | undefined;
    const stack = new Stack();
    stack.get("/disconnect", (c) => {
      requestSignal = c.signal;
      const source = new ReadableStream<Uint8Array>({
        start(controller) {
          controller.enqueue(new TextEncoder().encode("first"));
        },
        pull() {
          return new Promise<void>(() => {});
        },
        cancel() {
          cancelled = true;
        },
      });
      return c.body(source);
    });
    const server = stack.serve({ port: 0 });
    const port = await server.listen();
    try {
      const client = connect(port, "127.0.0.1");
      client.on("data", () => client.destroy());
      client.write("GET /disconnect HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n");
      await Promise.race([
        once(client, "close"),
        new Promise((resolve) => setTimeout(resolve, 1000)),
      ]);
      await new Promise((resolve) => setTimeout(resolve, 50));
      expect(cancelled).toBe(true);
      expect(requestSignal?.aborted).toBe(true);
    } finally {
      await server.stop();
    }
  });

});
