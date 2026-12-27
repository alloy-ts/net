// Server-Sent Events for JavaScript handlers: Hono `streamSSE` parity.
//
// Writes are demand-driven: await writeSSE()/heartbeat() before producing
// another frame. The ReadableStream queue is bounded to one frame, and
// cancellation aborts the producer's cooperative signal.

import { net } from "../dist/index.js";

// With a one-chunk queue, this also caps queued + producer-held frame bytes.
const MAX_SSE_FRAME_BYTES = 16 * 1024;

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

  const observeWrite = (promise: Promise<void>): Promise<void> => {
    // Attach a rejection observer synchronously so detached writes do not
    // become process-level unhandled rejections. This is diagnostic only:
    // JavaScript cannot tell here whether the caller will later await it.
    void promise.catch((error) => {
      if (!cancelled && !terminalError) {
        try {
          console.error("SSE write rejected; await and handle writeSSE/heartbeat failures", error);
        } catch {
          // Diagnostics must never create a second failure path.
        }
      }
    });
    return promise;
  };

  const write = (encode: () => Uint8Array): Promise<void> => {
    if (cancelled || closing) {
      return observeWrite(Promise.reject(new Error("SSE stream is closed")));
    }
    if (writePending) {
      return observeWrite(Promise.reject(
        new Error("await each SSE write before writing the next frame"),
      ));
    }
    writePending = true;
    inFlight = (async () => {
      try {
        // Encoding happens only after the single-writer check above, so
        // concurrent rejected writes cannot allocate unbounded frame buffers.
        const bytes = encode();
        if (bytes.byteLength > MAX_SSE_FRAME_BYTES) {
          throw new RangeError("SSE frame exceeds MAX_SSE_FRAME_BYTES");
        }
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
    return observeWrite(inFlight);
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
      return write(() => {
        // Bound UTF-16 input before allocating encoded fields, then
        // calculate the exact UTF-8 wire size (including SSE prefixes and
        // blank-line terminator) before constructing the native frame.
        const inputUnits =
          (event.data?.length ?? 0) +
          (event.event?.length ?? 0) +
          (event.id?.length ?? 0);
        if (inputUnits > MAX_SSE_FRAME_BYTES) {
          throw new RangeError("SSE event fields exceed the bounded input budget");
        }
        const encoder = new TextEncoder();
        let bytes = 1; // final blank-line terminator
        if (event.id !== undefined) bytes += 4 + encoder.encode(event.id).byteLength + 1;
        if (event.event !== undefined) bytes += 7 + encoder.encode(event.event).byteLength + 1;
        if (event.retry !== undefined) {
          bytes += 7 + String(Math.max(0, event.retry)).length + 1;
        }
        if (event.data !== undefined) {
          for (const line of event.data.split("\\n")) {
            bytes += 6 + encoder.encode(line).byteLength + 1;
          }
        }
        if (bytes > MAX_SSE_FRAME_BYTES) {
          throw new RangeError("SSE frame exceeds MAX_SSE_FRAME_BYTES");
        }
        const frame = net.sseFrame(event);
        const encoded = encoder.encode(frame);
        if (encoded.byteLength > MAX_SSE_FRAME_BYTES) {
          throw new RangeError("SSE frame exceeds MAX_SSE_FRAME_BYTES");
        }
        return encoded;
      });
    },
    heartbeat() {
      return write(() => new TextEncoder().encode(net.sseFrame({ comment: "heartbeat" })));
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
