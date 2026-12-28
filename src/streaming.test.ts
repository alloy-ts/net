import { describe, expect, test } from "vite-plus/test";
import { streamSSE } from "./streaming.ts";

describe("streamSSE", () => {
  test("waits for reader demand before queuing the next frame", async () => {
    let secondWriteFinished = false;
    let responseBody: ReadableStream<Uint8Array> | undefined;
    streamSSE(
      { body: (body) => ((responseBody = body as ReadableStream<Uint8Array>), body) },
      async (stream) => {
        await stream.writeSSE({ data: "first" });
        await stream.writeSSE({ data: "second" });
        secondWriteFinished = true;
      },
    );

    await Promise.resolve();
    expect(secondWriteFinished).toBe(false);
    const reader = responseBody!.getReader();
    const first = await reader.read();
    expect(first.done).toBe(false);
    expect(new TextDecoder().decode(first.value)).toContain("first");

    const second = await reader.read();
    expect(second.done).toBe(false);
    expect(new TextDecoder().decode(second.value)).toContain("second");
    await reader.read();
    expect(secondWriteFinished).toBe(true);
  });

  test("aborts the producer signal when the response reader cancels", async () => {
    let responseBody: ReadableStream<Uint8Array> | undefined;
    let producerSignal: AbortSignal | undefined;
    streamSSE(
      { body: (body) => ((responseBody = body as ReadableStream<Uint8Array>), body) },
      (stream) => {
        producerSignal = stream.signal;
        return new Promise<void>((resolve) => {
          stream.signal.addEventListener("abort", () => resolve(), { once: true });
        });
      },
    );

    expect(producerSignal?.aborted).toBe(false);
    await responseBody!.cancel();
    expect(producerSignal?.aborted).toBe(true);
  });

  test("wakes a capacity-blocked write when the producer fails", async () => {
    let responseBody: ReadableStream<Uint8Array> | undefined;
    const failure = new Error("producer failed");
    streamSSE(
      { body: (body) => ((responseBody = body as ReadableStream<Uint8Array>), body) },
      async (stream) => {
        await stream.writeSSE({ data: "first" });
        void stream.writeSSE({ data: "second" });
        throw failure;
      },
    );
    const reader = responseBody!.getReader();
    const first = await reader.read();
    expect(first.done).toBe(false);
    const second = await reader.read();
    expect(new TextDecoder().decode(second.value)).toContain("second");
    await expect(reader.read()).rejects.toThrow("producer failed");
    await reader.cancel().catch(() => undefined);
  });

  test("rejects a capacity-blocked write when the reader cancels", async () => {
    let responseBody: ReadableStream<Uint8Array> | undefined;
    let secondWriteRejected = false;
    let secondWriteStarted!: () => void;
    const started = new Promise<void>((resolve) => {
      secondWriteStarted = resolve;
    });
    streamSSE(
      { body: (body) => ((responseBody = body as ReadableStream<Uint8Array>), body) },
      async (stream) => {
        await stream.writeSSE({ data: "first" });
        const pending = stream.writeSSE({ data: "second" });
        secondWriteStarted();
        try {
          await pending;
        } catch {
          secondWriteRejected = true;
        }
      },
    );
    await started;
    await responseBody!.cancel();
    await new Promise((resolve) => setTimeout(resolve, 10));
    expect(secondWriteRejected).toBe(true);
  });

  test("rejects oversized frames before they enter the stream queue", async () => {
    let responseBody: ReadableStream<Uint8Array> | undefined;
    let writeError: unknown;
    streamSSE(
      { body: (body) => ((responseBody = body as ReadableStream<Uint8Array>), body) },
      async (stream) => {
        try {
          await stream.writeSSE({ data: "x".repeat(20 * 1024) });
        } catch (error) {
          writeError = error;
        }
      },
    );
    await Promise.resolve();
    expect(writeError).toBeInstanceOf(RangeError);
    await responseBody!.cancel().catch(() => undefined);
  });

  test("accepts a 2017-char data frame under the 16 KiB limit", async () => {
    let responseBody: ReadableStream<Uint8Array> | undefined;
    streamSSE(
      { body: (body) => ((responseBody = body as ReadableStream<Uint8Array>), body) },
      async (stream) => {
        await stream.writeSSE({ data: "x".repeat(2017) });
      },
    );
    const reader = responseBody!.getReader();
    const first = await reader.read();
    expect(first.value!.byteLength).toBeGreaterThan(2017);
    await reader.cancel();
  });

  test("bounds unawaited writes and settles the producer on cancellation", async () => {
    let responseBody: ReadableStream<Uint8Array> | undefined;
    let first: Promise<void> | undefined;
    let second: Promise<void> | undefined;
    let third: Promise<void> | undefined;
    let producerSettled!: () => void;
    const producerDone = new Promise<void>((resolve) => {
      producerSettled = resolve;
    });
    streamSSE(
      { body: (body) => ((responseBody = body as ReadableStream<Uint8Array>), body) },
      async (stream) => {
        try {
          first = stream.writeSSE({ data: "one" });
          second = stream.writeSSE({ data: "two" });
          third = stream.writeSSE({ data: "three" });
          await new Promise<void>((resolve) => {
            stream.signal.addEventListener("abort", () => resolve(), { once: true });
          });
        } finally {
          producerSettled();
        }
      },
    );
    await expect(third).rejects.toThrow(/too many pending SSE writes/);
    await responseBody!.cancel();
    await producerDone;
    await Promise.allSettled([first!, second!]);
  });
});
