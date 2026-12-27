// Server-Sent Events for JavaScript handlers: Hono `streamSSE` parity.
//
// Writes are demand-driven: await writeSSE()/heartbeat() before producing
// another frame. The ReadableStream queue is bounded to one frame, and
// cancellation aborts the producer's cooperative signal.

import { net } from "../dist/index.js";

// With a one-chunk queue, this also caps queued + producer-held frame bytes.
const MAX_SSE_FRAME_BYTES = 16 * 1024;

// Count UTF-8 bytes without allocating an encoded copy of an untrusted
// field. Stop as soon as the frame budget is exceeded.
function utf8LengthWithin(value: string, limit: number): number | undefined {
  let bytes = 0;
  for (let index = 0; index < value.length; index++) {
    const unit = value.charCodeAt(index);
    if (unit <= 0x7f) bytes += 1;
    else if (unit <= 0x7ff) bytes += 2;
    else if (unit >= 0xd800 && unit <= 0xdbff) {
      const next = value.charCodeAt(index + 1);
      if (next >= 0xdc00 && next <= 0xdfff) {
        bytes += 4;
        index++;
      } else {
        bytes += 3; // TextEncoder replaces an unpaired surrogate.
      }
    } else {
      bytes += 3;
    }
    if (bytes > limit) return undefined;
  }
  return bytes;
}

function retryText(retry: number): string {
  if (Number.isNaN(retry) || retry <= 0) return "0";
  if (!Number.isFinite(retry) || retry >= 18_446_744_073_709_551_616) {
    return "18446744073709551615";
  }
  return Math.trunc(retry).toString();
}

function sseFrameWithinLimit(event: SSEEventInit): Uint8Array {
  let size = 1; // final blank-line terminator
  const addField = (value: string | undefined, prefix: number): void => {
    if (value === undefined) return;
    const bytes = utf8LengthWithin(value, MAX_SSE_FRAME_BYTES - size - prefix - 1);
    if (bytes === undefined) throw new RangeError("SSE frame exceeds MAX_SSE_FRAME_BYTES");
    size += prefix + bytes + 1;
  };

  addField(event.id, 4); // "id: " + newline
  addField(event.event, 7); // "event: " + newline
  if (event.retry !== undefined) addField(retryText(event.retry), 7);
  if (event.data !== undefined) {
    const dataBytes = utf8LengthWithin(event.data, MAX_SSE_FRAME_BYTES - size);
    if (dataBytes === undefined) throw new RangeError("SSE frame exceeds MAX_SSE_FRAME_BYTES");
    let lines = 1;
    for (let index = 0; index < event.data.length; index++) {
      if (event.data.charCodeAt(index) === 10) lines++;
    }
    size += dataBytes + lines * 7; // each "data: " line plus newline
  }
  if (size > MAX_SSE_FRAME_BYTES) {
    throw new RangeError("SSE frame exceeds MAX_SSE_FRAME_BYTES");
  }
  return new Uint8Array(net.sseFrame(event));
}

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
        // Enforce the actual encoded frame budget before allocating the
        // complete serialized frame; ordinary 2 KiB ASCII events remain valid.
        return sseFrameWithinLimit(event);
      });
    },
    heartbeat() {
      return write(() => new Uint8Array(net.sseFrame({ comment: "heartbeat" })));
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
