// Client is not a separate hierarchy: it is a Stack whose innermost
// handler is transport (fetch) instead of a route table. This thin
// wrapper exists only for ergonomics — Stack.get registers a route,
// Client.get sends a request; the names would collide on one object.
// Middleware is supplied up front: registration order is dispatch
// order, so layers after the terminal transport would never run.
import { net } from "../dist/index.js";

type Middleware = Parameters<InstanceType<typeof net.Stack>["use"]>[0];

export interface ClientOptions {
  baseUrl?: string;
  /** Transport. Defaults to global fetch; pass stack.request for in-process. */
  fetch?: (input: string, init?: RequestInit) => Promise<Response>;
  middleware?: Middleware[];
}

export class Client {
  readonly stack: InstanceType<typeof net.Stack>;
  private readonly baseUrl: string;

  constructor(options: ClientOptions = {}) {
    this.baseUrl = (options.baseUrl ?? "").replace(/\/$/, "");
    const transport =
      options.fetch ?? ((input: string, init?: RequestInit) => globalThis.fetch(input, init));
    const baseUrl = this.baseUrl;
    this.stack = new net.Stack();
    for (const middleware of options.middleware ?? []) {
      this.stack.use("/*", middleware as never);
    }
    this.stack.all("/*", async (c) => {
      const parsed = new URL(c.req.url, "http://localhost");
      const url = baseUrl
        ? `${baseUrl}${parsed.pathname}${parsed.search}`
        : c.req.url;
      const body =
        c.req.method === "GET" || c.req.method === "HEAD"
          ? undefined
          : await c.req.arrayBuffer();
      const headers = Object.fromEntries(
        Object.entries(c.req.header()).filter(
          ([name]) =>
            !["host", "content-length", "connection", "transfer-encoding"].includes(
              name.toLowerCase(),
            ),
        ),
      );
      return transport(url, {
        method: c.req.method,
        headers,
        body: body && body.byteLength > 0 ? body : undefined,
      });
    });
  }

  request(path: string, init?: RequestInit): Promise<Response> {
    return this.stack.request(path, init) as Promise<Response>;
  }

  get(path: string, init?: RequestInit): Promise<Response> {
    return this.request(path, { ...init, method: "GET" });
  }

  post(path: string, body?: RequestInit["body"], init?: RequestInit): Promise<Response> {
    return this.request(path, { ...init, method: "POST", body });
  }
}
