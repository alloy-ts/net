// Server-Sent Events for JavaScript handlers: Hono `streamSSE` parity.
//
// The framing is the core's (`net.sseFrame`), so the bytes on the wire
// are the same the Rust helper produces. The body is a stream: the
// events reach the client as they are written, not as one buffered
// blob.

import { net } from "../dist/index.js";

/** One Server-Sent Event. */
export interface SSEEventInit {
  data?: string;
  event?: string;
  id?: string;
  /** Reconnection delay in milliseconds. */
  retry?: number;
}

/** The producer side of an SSE response. */
export interface SSEStream {
  /** Write one event. */
  writeSSE(event: SSEEventInit): void;
  /** Write a heartbeat: a comment frame the client ignores. */
  heartbeat(): void;
  /** End the stream. */
  close(): void;
}

/** The part of the Hono context `streamSSE` needs. */
export interface SSECContext {
  body(data: unknown, status?: number, headers?: Record<string, string>): unknown;
}

/**
 * Hono `streamSSE` parity: the callback writes events, the response
 * body is the framed stream.
 *
 * The callback runs while the response is on the wire, so the events
 * arrive as they are written.
 */
export function streamSSE(
  c: SSECContext,
  produce: (stream: SSEStream) => void | Promise<void>,
): unknown {
  let controller: ReadableStreamDefaultController<Uint8Array> | undefined;
  const body = new ReadableStream<Uint8Array>({
    start(inner) {
      controller = inner;
    },
  });
  const close = () => {
    try {
      controller?.close();
    } catch {
      // Already closed: the producer and the response raced.
    }
  };
  const stream: SSEStream = {
    writeSSE(event) {
      controller?.enqueue(new Uint8Array(net.sseFrame(event)));
    },
    heartbeat() {
      controller?.enqueue(new Uint8Array(net.sseFrame({ comment: "heartbeat" })));
    },
    close,
  };
  void (async () => {
    try {
      await produce(stream);
    } finally {
      close();
    }
  })();
  return c.body(body, undefined, {
    "content-type": "text/event-stream",
    "cache-control": "no-cache",
  });
}
