// Declarative serve overlay: one options object compiles into a
// Stack, and a Server hosts it. Stack routes, server listens — the
// overlay is only a shorter way to say both. No separate definition
// layer: routes close over whatever schema/data wiring the caller
// already has.
//
// Handler shape: the argument is the web Request, augmented with
// `params` and the Context surface (`req`, `env`, `text`, `json`,
// `html`, `status`, `header`, `set`, `get`, `notFound`,
// `res`), so both `(request) => new Response(...)` and
// `(c) => c.text(...)` handlers work. The full Context is also the
// third argument. `request.text()` / `request.json()` with no
// argument read the body; with an argument they build a response,
// matching Context.
//
// Deferred, explicitly: websocket upgrade (needs a duplex channel
// in the core, not an options field), idleTimeout and tls (listener
// configuration the native listener does not expose yet). Passing
// any of them throws instead of being silently ignored.
import { net } from "../dist/index.js";

type Stack = InstanceType<typeof net.Stack>;
type Context = Parameters<Parameters<Stack["get"]>[1]>[0];
type Middleware = Parameters<Stack["use"]>[0];

/** The augmented request handed to overlay handlers. */
export type ServeRequest = Request &
  Omit<Context, "text" | "json"> & {
    params: Record<string, string>;
    text: Context["text"] & Request["text"];
    json: Context["json"] & Request["json"];
  };

export type ServeHandler = (
  request: ServeRequest,
  next: () => Promise<void>,
  context: Context,
) => Response | void | Promise<Response | void>;

export type ServeErrorHandler = (
  error: unknown,
  request: ServeRequest,
  context: Context,
) => Response | void | Promise<Response | void>;

export type RouteValue =
  | ServeHandler
  | Response
  | Partial<Record<string, ServeHandler | Response>>;

export interface ServeOptions {
  port?: number;
  host?: string;
  /** Alias for `host`. */
  hostname?: string;
  routes?: Record<string, RouteValue>;
  /** Fallback handler for requests no route matches. */
  fetch?: ServeHandler;
  /** Middleware layers, first is outermost. */
  middleware?: Middleware[];
  /** Error boundary: a handler error becomes this response. */
  error?: ServeErrorHandler;
  /** Handler timeout budget in milliseconds (stack timeout). */
  timeoutMs?: number;
}

function augment(c: Context): ServeRequest {
  const request = c.req.raw as ServeRequest;
  const rawText = request.text.bind(request);
  const rawJson = request.json.bind(request);
  Object.assign(request, {
    params: c.req.param(),
    req: c.req,
    env: c.env,
    executionCtx: c.executionCtx,
    finalized: c.finalized,
    param: (name?: string) => (name === undefined ? c.req.param() : c.req.param(name)),
    query: (name?: string) => (name === undefined ? c.req.query() : c.req.query(name)),
    html: (...args: Parameters<Context["html"]>) => c.html(...args),
    status: (code: number) => c.status(code),
    header: (...args: Parameters<Context["header"]>) => c.header(...args),
    set: (key: string, value: unknown) => c.set(key, value),
    get: (key: string) => c.get(key),
    notFound: () => c.notFound(),
    res: () => c.res(),
    text: (...args: unknown[]) =>
      args.length === 0 ? rawText() : c.text(...(args as Parameters<Context["text"]>)),
    json: (...args: unknown[]) =>
      args.length === 0 ? rawJson() : c.json(...(args as Parameters<Context["json"]>)),
  });
  return request;
}

function adapt(handler: ServeHandler) {
  return (c: Context, next: () => Promise<void>) => handler(augment(c), next, c);
}

function adaptValue(value: ServeHandler | Response): ServeHandler {
  if (value instanceof Response) {
    // Static response: clone per request, the original stays unused.
    return () => value.clone();
  }
  return value;
}

function checkUnsupported(options: ServeOptions): void {
  for (const key of ["websocket", "idleTimeout", "tls", "unix"] as const) {
    if ((options as Record<string, unknown>)[key] !== undefined) {
      throw new TypeError(
        `serve option "${key}" is not supported yet (deferred, see docs/server.md)`,
      );
    }
  }
}

/** Compile serve options into a Stack. */
export function compileServeOptions(options: ServeOptions): Stack {
  checkUnsupported(options);
  const stack = new net.Stack(
    options.timeoutMs === undefined ? undefined : { timeoutMs: options.timeoutMs },
  );
  for (const middleware of options.middleware ?? []) {
    stack.use("/*", middleware as never);
  }
  for (const [path, value] of Object.entries(options.routes ?? {})) {
    if (typeof value === "function" || value instanceof Response) {
      stack.all(path, adapt(adaptValue(value)) as never);
    } else {
      for (const [method, handler] of Object.entries(value)) {
        if (handler !== undefined) {
          stack.on(method.toUpperCase(), path, adapt(adaptValue(handler)) as never);
        }
      }
    }
  }
  if (options.fetch) {
    stack.notFound(adapt(options.fetch) as never);
  }
  if (options.error) {
    const error = options.error;
    stack.onError((async (err: unknown, c: Context) => {
      const response = await error(err, augment(c), c);
      return response ?? new Response("Internal Server Error", { status: 500 });
    }) as never);
  }
  return stack;
}

/**
 * The server: listener hosting a stack, with the overlay surface
 * (`listen`, `reload`, `url`, `address`, `close`). A real subclass
 * of the native Server, so `instanceof Server` holds.
 *
 * Reload swaps the compiled stack behind a delegating outer stack;
 * the listener itself never rebinds.
 */
export class OverlayServer extends net.Server {
  #outer: Stack;
  #current: Stack;
  #options: ServeOptions | undefined;
  #ready: Promise<number> | undefined;

  constructor(current: Stack, options?: ServeOptions) {
    const outer = new net.Stack();
    super(outer, {
      port: options?.port,
      host: options?.host ?? options?.hostname,
    });
    this.#outer = outer;
    this.#current = current;
    this.#options = options;
    outer.all("/*", (c) =>
      this.#current.request(c.req.raw, undefined, c.env, c.executionCtx),
    );
  }

  /** The stack currently being served (swapped by `reload`). */
  get stack(): Stack {
    return this.#current;
  }

  get url(): string {
    return `http://${this.host}:${this.port}/`;
  }

  address(): { port: number; host: string } {
    return { port: this.port, host: this.host };
  }

  /** Resolves with the bound port once listening. */
  get ready(): Promise<number> {
    return this.#ready ?? Promise.resolve(this.port);
  }

  override start(): Promise<number> {
    if (this.#ready === undefined) {
      this.#ready = super.start();
      // Awaiters still see the rejection via `ready`; this only
      // prevents an unhandled rejection before anyone awaits it.
      this.#ready.catch(() => undefined);
    }
    return this.#ready;
  }

  /**
   * Bind and listen. Resolves with the bound port; an optional
   * callback is invoked once listening.
   */
  async listen(
    port?: number | { port?: number; host?: string; hostname?: string },
    host?: string | (() => void),
    callback?: () => void,
  ): Promise<number> {
    if (this.listening) throw new Error("server already listening");
    const options =
      typeof port === "object" && port !== null ? port : { port, host: undefined };
    const listenHost =
      options.host ?? options.hostname ?? (typeof host === "string" ? host : undefined);
    const done = typeof host === "function" ? host : callback;
    if (
      (options.port !== undefined && options.port !== this.port) ||
      (listenHost !== undefined && listenHost !== this.host)
    ) {
      // Listener address lives in the outer stack's shared inner
      // state; constructing a native Server over it before start
      // reconfigures the address this server will bind.
      new net.Server(this.#outer, {
        port: options.port ?? this.port,
        host: listenHost ?? this.host,
      });
    }
    const bound = await this.start();
    done?.();
    return bound;
  }

  /** Alias for `stop()`. */
  close(callback?: () => void): Promise<void> {
    const stopped = this.stop();
    if (callback) void stopped.then(callback);
    return stopped;
  }

  /**
   * Replace routes/fetch/middleware/error without rebinding the
   * listener. Port and host cannot change here.
   */
  reload(options: ServeOptions): this {
    checkUnsupported(options);
    if (
      (options.port !== undefined && options.port !== this.port) ||
      ((options.host ?? options.hostname) !== undefined &&
        (options.host ?? options.hostname) !== this.host)
    ) {
      throw new TypeError("reload cannot change port or host; stop and serve again");
    }
    this.#options = { ...this.#options, ...options };
    this.#current = compileServeOptions(this.#options);
    return this;
  }

  /** In-process dispatch into the current stack, no socket. */
  fetch(request: Request): Promise<Response> {
    return this.#current.request(request) as Promise<Response>;
  }
}

/**
 * Serve declarative options: compile routes into a stack, host it
 * on a server, and start listening immediately. Binding is async
 * underneath, so `await server.ready` for the bound port when
 * `port: 0` (or before the first request).
 */
export function serve(options: ServeOptions = {}): OverlayServer {
  checkUnsupported(options);
  const server = new OverlayServer(compileServeOptions(options), options);
  void server.start();
  return server;
}

/**
 * Create a server hosting a stack or a single handler, not yet
 * listening. Call `await server.listen(port, host)`.
 */
export function createServer(
  stackOrHandler: Stack | ServeHandler,
  options: ServeOptions = {},
): OverlayServer {
  checkUnsupported(options);
  const stack =
    stackOrHandler instanceof net.Stack
      ? stackOrHandler
      : compileServeOptions({ ...options, fetch: stackOrHandler });
  return new OverlayServer(stack, options);
}
