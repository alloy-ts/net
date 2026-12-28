import { describe, expect, test } from "vite-plus/test";
import { Blob, File, Headers, Request, Response, Stack, fetch, net } from "./main.ts";

// The Web facades are Rust-defined subclasses of the global built-ins
// (src/web.rs: get_global + Reflect.construct + Object.setPrototypeOf).
// These assertions pin instanceof for both the subclass and the global
// class, plus built-in methods working on Rust-constructed instances.
describe("Rust-defined Web subclasses", () => {
  test("Request/Response/File are subclasses of the globals", async () => {
    const request = new Request("http://localhost/", {
      method: "POST",
      headers: { "x-test": "yes" },
      body: "hello",
    });
    expect(request).toBeInstanceOf(Request);
    expect(request).toBeInstanceOf(globalThis.Request);
    expect(request.headers.get("x-test")).toBe("yes");
    const clone = request.clone();
    expect(clone).toBeInstanceOf(Request);
    expect(await clone.text()).toBe("hello");
    expect(typeof request.start).toBe("function");

    const response = new Response("body", { status: 201 });
    expect(response).toBeInstanceOf(Response);
    expect(response).toBeInstanceOf(globalThis.Response);
    expect(response.status).toBe(201);
    expect(await response.text()).toBe("body");
    expect(Response.json({ ok: true }).status).toBe(200);
    expect(Response.error().type).toBe("error");
    expect(() => Response.redirect("http://localhost/", 200)).toThrow(RangeError);

    const file = new File("./package.json");
    expect(file).toBeInstanceOf(File);
    expect(file).toBeInstanceOf(globalThis.File);
    expect(file).toBeInstanceOf(Blob);
    expect(file.name).toBe("package.json");
    expect(await file.text()).toContain('"name": "@alloy-ts/net"');
    expect(await new Response(file).text()).toContain('"name": "@alloy-ts/net"');
  });

  test("native net.File body and net.Request fetch input via instance_of", async () => {
    const nativeFile = new net.File("./package.json");
    expect(await new Response(nativeFile).text()).toContain('"name": "@alloy-ts/net"');

    const stack = new Stack();
    const server = stack.serve({ port: 0 });
    stack.post("/echo", async (c) => c.text(await c.req.text()));
    const port = await server.listen();
    try {
      const nativeRequest = new net.Request(`http://127.0.0.1:${port}/echo`, {
        method: "POST",
        body: "native-input",
      });
      const response = await fetch(nativeRequest);
      expect(response).toBeInstanceOf(Response);
      expect(await response.text()).toBe("native-input");
    } finally {
      await server.stop();
    }
  });

  test("Blob/Headers are the globals and class identity is stable", () => {
    expect(Blob).toBe(globalThis.Blob);
    expect(Headers).toBe(globalThis.Headers);
    expect(net.web().Request).toBe(Request);
    expect(net.web().Response).toBe(Response);
    expect(net.web().File).toBe(File);
    expect(net.web().fetch).toBe(fetch);
    expect(Object.getPrototypeOf(Request)).toBe(globalThis.Request);
    expect(Object.getPrototypeOf(Response)).toBe(globalThis.Response);
    expect(Object.getPrototypeOf(File)).toBe(globalThis.File);
  });
});

describe("malformed byte views", () => {
  test("File.write rejects a view outside its backing buffer", () => {
    const file = new File("./package.json");
    const view = { buffer: new ArrayBuffer(4), byteOffset: 3, byteLength: 10 };
    expect(() => file.write(view as never)).toThrow(/outside its backing ArrayBuffer/);
  });
});
