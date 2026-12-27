// Server-Sent Events for JavaScript handlers: Hono `streamSSE` parity.
//
// Writes are demand-driven: await writeSSE()/heartbeat() before producing
// another frame. The ReadableStream queue is bounded to one frame, and
// cancellation aborts the producer's cooperative signal.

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
  /** Write one event, waiting until the consumer has capacity. */
  writeSSE(event: SSEEventInit): Promise<void>;
  /** Write a heartbeat, waiting until the consumer has capacity. */
  heartbeat(): Promise<void>;
  /** Signal producer cancellation when the response consumer disconnects. */
  readonly signal: AbortSignal;
  /** End the stream. */
  close(): void;
}

/** The part of the Hono context `streamSSE` needs. */
export interface SSECContext {
  body(data: unknown, status?: number, headers?: Record<string, string>): unknown;
}

/**
 * Hono `streamSSE` parity. Producers should await each write:
 *
 * ```ts
 * await stream.writeSSE({ data: "hello" });
 * ```
 *
 * At most one frame is queued for the reader. Cancellation aborts
 * `stream.signal`; producers must observe it to stop their own work.
 */
export function streamSSE(
  c: SSECContext,
  produce: (stream: SSEStream) => void | Promise<void>,
): unknown {
  let controller: ReadableStreamDefaultController<Uint8Array> | undefined;
  let cancelled = false;
  let closing = false;
  let writePending = false;
  let terminalError: unknown;
  let capacityWaiter: (() => void) | undefined;

  const wakeCapacityWaiter = (): void => {
    const wake = capacityWaiter;
    capacityWaiter = undefined;
    wake?.();
  };
  let inFlight: Promise<void> = Promise.resolve();
  const aborter = new AbortController();

  const body = new ReadableStream<Uint8Array>(
    {
      start(inner) {
        controller = inner;
      },
      pull() {
        wakeCapacityWaiter();
      },
      cancel(reason) {
        cancelled = true;
        aborter.abort(reason);
        wakeCapacityWaiter();
      },
    },
    { highWaterMark: 1 },
  );

  const write = async (bytes: Uint8Array): Promise<void> => {
    if (cancelled || closing) throw new Error("SSE stream is closed");
    if (writePending) {
      throw new Error("await each SSE write before writing the next frame");
    }
    writePending = true;
    inFlight = (async () => {
      try {
        while (!cancelled && !terminalError && controller && (controller.desiredSize ?? 0) <= 0) {
          await new Promise<void>((resolve) => {
            capacityWaiter = resolve;
          });
        }
        if (terminalError) throw terminalError;
        if (cancelled || !controller) throw new Error("SSE stream is closed");
        controller.enqueue(bytes);
      } finally {
        writePending = false;
      }
    })();
    // Observe detached writes immediately without changing the promise
    // returned to a caller that correctly awaits it.
    void inFlight.catch((error) => {
      if (!cancelled && !terminalError) {
        try {
          console.error("Unobserved SSE write rejection; await writeSSE/heartbeat", error);
        } catch {
          // Diagnostics must never create a second failure path.
        }
      }
    });
    return inFlight;
  };

  const close = (): void => {
    if (closing || cancelled) return;
    closing = true;
    const finish = (): void => {
      if (!cancelled) {
        try {
          controller?.close();
        } catch {
          // The consumer may have cancelled while the final write settled.
        }
      }
    };
    void inFlight.then(finish, finish);
  };

  const stream: SSEStream = {
    signal: aborter.signal,
    writeSSE(event) {
      return write(new Uint8Array(net.sseFrame(event)));
    },
    heartbeat() {
      return write(new Uint8Array(net.sseFrame({ comment: "heartbeat" })));
    },
    close,
  };

  void (async () => {
    try {
      await produce(stream);
    } catch (error) {
      if (!cancelled) {
        terminalError = error;
        aborter.abort(error);
        wakeCapacityWaiter();
        try {
          controller?.error(error);
        } catch {
          // Already closed or cancelled.
        }
      }
    } finally {
      close();
    }
  })();

  return c.body(body, undefined, {
    "content-type": "text/event-stream",
    "cache-control": "no-cache",
  });
}
