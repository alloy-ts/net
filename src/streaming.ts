// Server-Sent Events for JavaScript handlers: Hono `streamSSE` parity.
//
// Writes are demand-driven: await writeSSE()/heartbeat() before producing
// another frame. The ReadableStream queue is bounded to one frame, and
// cancellation aborts the producer's cooperative signal.

import { net } from "../dist/index.js";

// With a one-chunk queue, this also caps queued + producer-held frame bytes.
const MAX_SSE_FRAME_BYTES = 16 * 1024;
// Pending-write cap is derived from the stream queue size: one frame
// queued per high-water-mark slot, plus one producer-held frame
// waiting for capacity. Keep the two numbers tied, never literals.
const SSE_HIGH_WATER_MARK = 1;
const MAX_PENDING_SSE_WRITES = SSE_HIGH_WATER_MARK + 1;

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

  let terminalError: unknown;
  let capacityWaiter: (() => void) | undefined;

  const wakeCapacityWaiter = (): void => {
    const wake = capacityWaiter;
    capacityWaiter = undefined;
    wake?.();
  };
  let inFlight: Promise<void> = Promise.resolve();
  // Encoded frames held by this producer: one queued for the reader
  // plus one waiting for capacity. Further unawaited writes reject
  // instead of growing pending frames without bound; await each
  // write to apply backpressure.
  let pendingWrites = 0;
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
    { highWaterMark: SSE_HIGH_WATER_MARK },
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
    if (pendingWrites >= MAX_PENDING_SSE_WRITES) {
      return observeWrite(
        Promise.reject(new Error("too many pending SSE writes; await writeSSE/heartbeat")),
      );
    }
    pendingWrites += 1;
    let bytes: Uint8Array;
    try {
      bytes = encode();
      if (bytes.byteLength > MAX_SSE_FRAME_BYTES) {
        throw new RangeError("SSE frame exceeds MAX_SSE_FRAME_BYTES");
      }
    } catch (error) {
      pendingWrites -= 1;
      return observeWrite(Promise.reject(error));
    }
    const run = async (): Promise<void> => {
      while (!cancelled && !terminalError && controller && (controller.desiredSize ?? 0) <= 0) {
        await new Promise<void>((resolve) => {
          capacityWaiter = resolve;
        });
        // Let a producer failure/cancel landing in the same tick win
        // over enqueueing a queued frame.
        await Promise.resolve();
      }
      if (terminalError) throw terminalError;
      if (cancelled || !controller) throw new Error("SSE stream is closed");
      controller.enqueue(bytes);
    };
    const mine = inFlight.then(run, run);
    inFlight = mine;
    void mine.then(
      () => {
        pendingWrites -= 1;
      },
      () => {
        pendingWrites -= 1;
      },
    );
    return observeWrite(mine);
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
        // Bound serializer input before constructing the complete frame.
        // SSE line prefixes/UTF-8 expansion are conservatively budgeted at
        // eight output bytes per UTF-16 code unit plus fixed framing.
        const inputUnits =
          (event.data?.length ?? 0) + (event.event?.length ?? 0) + (event.id?.length ?? 0);
        if (inputUnits > MAX_SSE_FRAME_BYTES) {
          throw new RangeError("SSE event fields exceed the frame input budget");
        }
        const frame = net.sseFrame(event);
        if (frame.length > MAX_SSE_FRAME_BYTES) {
          throw new RangeError("SSE frame exceeds MAX_SSE_FRAME_BYTES");
        }
        return Uint8Array.from(frame as unknown as Uint8Array);
      });
    },
    heartbeat() {
      return write(() =>
        Uint8Array.from(net.sseFrame({ comment: "heartbeat" }) as unknown as Uint8Array),
      );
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
