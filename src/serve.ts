// Declarative serve overlay: one options object compiles into a
// Stack generation, and a Server hosts it through the core
// ActiveSlot. Stack routes, server listens — the overlay is only a
// shorter way to say both. No separate definition layer: routes
// close over whatever schema/data wiring the caller already has.
//
// Handler shape is Context-first: `(c, next) => c.text(...)`, with
// `c.req` unmodified and `c.signal` the framework-owned
// cancellation signal. The raw `(request) => Response` shape exists
// only at the serverless fetch adapter boundary.
//
// Reload is a generation transaction: merge patch against the
// retained options snapshot (imperative registrations included),
// compile, publish through the native slot. In-flight requests keep
// their generation; the listener never rebinds. Direct-stack
// servers have no overlay base and reload rejects.
//
// Deferred, explicitly: websocket upgrade, idleTimeout, tls, unix.
// Passing any of them throws instead of being silently ignored.
import { net } from "../dist/index.js";

// Captured before main.ts replaces `net.Server` with the overlay
// class below: the native listener is the superclass.
const NativeServer = net.Server;

type Stack = InstanceType<typeof net.Stack>;
export type ServeContext = Parameters<Parameters<Stack["get"]>[1]>[0] & {
  signal: AbortSignal;
};
type Context = ServeContext;
type Middleware = Parameters<Stack["use"]>[0];

/** Context-first overlay handler. */
export type ServeHandler = (
  c: Context,
  next: () => Promise<void>,
) => Response | void | Promise<Response | void>;

export type ServeErrorHandler = (
  error: unknown,
  c: Context,
) => Response | void | Promise<Response | void>;

/** Reload patch: `undefined` keeps, `null` clears, value sets. */
export type ServeReloadOptions = {
  [K in keyof ServeOptions]?: ServeOptions[K] | null;
};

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
  /** Graceful drain bound for stop(), ms. Default 30000; 0 = immediate abort. */
  drainTimeoutMs?: number;
}

function adaptValue(value: ServeHandler | Response): ServeHandler {
  if (value instanceof Response) {
    // Static Response is buffered-only, and a web Response body is
    // a stream whose origin cannot be inspected: only null-body
    // responses are replayable by construction. Body-bearing
    // static routes use a factory: `() => new Response(...)`.
    if (value.body !== null) {
      throw new TypeError(
        "static route Response with a body is not replayable; use a factory handler",
      );
    }
    return () => value.clone();
  }
  return value;
}

const SERVE_OPTION_KEYS = new Set([
  "port",
  "host",
  "hostname",
  "routes",
  "fetch",
  "middleware",
  "error",
  "timeoutMs",
  "drainTimeoutMs",
]);

function checkUnsupported(options: ServeOptions): void {
  for (const key of Object.keys(options)) {
    if (["websocket", "idleTimeout", "tls", "unix"].includes(key)) {
      if ((options as Record<string, unknown>)[key] !== undefined) {
        throw new TypeError(
          `serve option "${key}" is not supported yet (deferred, see docs/server.md)`,
        );
      }
    } else if (!SERVE_OPTION_KEYS.has(key)) {
      throw new TypeError(`unknown serve option "${key}"`);
    }
  }
  const host = options.host ?? undefined;
  const hostname = options.hostname ?? undefined;
  if (host !== undefined && hostname !== undefined && host !== hostname) {
    throw new TypeError("serve options host and hostname conflict");
  }
  if (options.timeoutMs !== undefined && options.timeoutMs !== null) {
    if (!Number.isFinite(options.timeoutMs) || options.timeoutMs < 0) {
      throw new RangeError("serve option timeoutMs must be a finite number >= 0");
    }
  }
  if (options.drainTimeoutMs !== undefined && options.drainTimeoutMs !== null) {
    if (!Number.isFinite(options.drainTimeoutMs) || options.drainTimeoutMs < 0) {
      throw new RangeError("serve option drainTimeoutMs must be a finite number >= 0");
    }
  }
  if (options.port !== undefined && options.port !== null) {
    if (!Number.isInteger(options.port) || options.port < 0 || options.port > 65535) {
      throw new RangeError("serve option port must be an integer from 0 to 65535");
    }
  }
}

/** Compile serve options into a Stack. */
export function compileServeOptions(options: ServeOptions): Stack {
  checkUnsupported(options);
  const stack = new net.Stack(
    options.timeoutMs === undefined ? undefined : { timeoutMs: options.timeoutMs },
  );
  // Composition, outermost first: timeout (stack budget) -> error
  // boundary -> middleware -> router -> fetch fallback. Method-map
  // routes register per method so core (path, method) matching
  // produces 405 + Allow and HEAD fallback.
  for (const middleware of options.middleware ?? []) {
    stack.use("/*", middleware as never);
  }
  for (const [path, value] of Object.entries(options.routes ?? {})) {
    if (typeof value === "function" || value instanceof Response) {
      stack.all(path, adaptValue(value) as never);
    } else {
      for (const [method, handler] of Object.entries(value)) {
        if (handler === undefined) continue;
        const verb = method.toUpperCase();
        if (!["GET","POST","PUT","DELETE","PATCH","HEAD","OPTIONS","QUERY","ALL"].includes(verb)) {
          throw new TypeError(`unknown route method "${method}"`);
        }
        const fn = adaptValue(handler) as never;
        if (verb === "ALL") stack.all(path, fn);
        else stack.on(verb as never, path as never, fn);
      }
    }
  }
  if (options.fetch) {
    stack.notFound(options.fetch as never);
  }
  if (options.error) {
    const error = options.error;
    stack.onError((async (err: unknown, c: Context) => {
      const response = await error(err, c);
      return response ?? new Response("Internal Server Error", { status: 500 });
    }) as never);
  }
  return stack;
}

type ImperativeKind = "route" | "middleware" | "notFound" | "error";
interface Imperative {
  kind: ImperativeKind;
  apply: (stack: Stack) => void;
}

type Lifecycle = "idle" | "binding" | "listening" | "stopping";

/**
 * The server: listener hosting a stack generation, itself carrying
 * the application surface. Construct, register, then
 * `await server.start()` — manual and blocking, resolves only on
 * stop. `listen()` binds without blocking; `ready` is a fresh
 * promise per bind attempt resolving the bound port.
 */
export class Server extends NativeServer {
  #current: Stack;
  #options: ServeOptions;
  #direct: boolean;
  #imperative: Imperative[] = [];
  #stackHandle: Stack | undefined;
  #state: Lifecycle = "idle";
  #starting: Promise<number> | undefined;
  #stopping: Promise<void> | undefined;
  #stopped: { promise: Promise<void>; resolve: () => void } | undefined;
  #ready: Promise<number>;
  #readyResolve!: (port: number) => void;
  #readyReject!: (error: unknown) => void;
  #readySettled = false;
  #configuredPort: number | undefined;
  #reloadTail: Promise<void> = Promise.resolve();
  #reloadPending = 0;

  constructor(
    stackOrHandlerOrOptions?: Stack | ServeHandler | ServeOptions,
    options: ServeOptions = {},
  ) {
    const isStack = stackOrHandlerOrOptions instanceof net.Stack;
    const isHandler = typeof stackOrHandlerOrOptions === "function";
    if (
      !isStack &&
      !isHandler &&
      stackOrHandlerOrOptions !== undefined &&
      (typeof stackOrHandlerOrOptions !== "object" ||
        stackOrHandlerOrOptions === null ||
        Array.isArray(stackOrHandlerOrOptions))
    ) {
      throw new TypeError("Server argument must be a Stack, handler, or options object");
    }
    if (!isStack && !isHandler && stackOrHandlerOrOptions !== undefined) {
      options = { ...stackOrHandlerOrOptions, ...options };
    }
    checkUnsupported(options);
    if (isStack) {
      for (const key of Object.keys(options)) {
        if (!["port", "host", "hostname"].includes(key) && (options as Record<string, unknown>)[key] !== undefined) {
          throw new TypeError(`serve option "${key}" cannot configure a supplied Stack; only port/host/hostname are listener options`);
        }
      }
    }
    const current = isStack
      ? (stackOrHandlerOrOptions as Stack)
      : isHandler
        ? compileServeOptions({ ...options, fetch: stackOrHandlerOrOptions as ServeHandler })
        : compileServeOptions(options);
    super(current, {
      port: options.port,
      host: options.host ?? options.hostname,
    });
    this.#current = current;
    this.#direct = isStack;
    this.#options = isHandler
      ? { ...options, fetch: stackOrHandlerOrOptions as ServeHandler }
      : { ...options };
    if (this.#options.host !== undefined) delete this.#options.hostname;
    this.#configuredPort = options.port;
    this.#ready = Promise.resolve(0);
    this.#newReady();
  }

  #newReady(): void {
    this.#readySettled = false;
    this.#ready = new Promise<number>((resolve, reject) => {
      this.#readyResolve = resolve;
      this.#readyReject = reject;
    });
    // Awaiters still see rejection; this prevents unhandled
    // rejection when nobody grabbed `ready` (serve() failure).
    this.#ready.catch(() => undefined);
  }

  /** Stable Stack-compatible handle; old references delegate to this Server's current generation. */
  #stackView(prefixes: string[]): Stack {
    const basePathMethod = Object.getOwnPropertyDescriptor(
      Object.getPrototypeOf(this.#current),
      "basePath",
    )?.value as (this: Stack, path: string) => Stack;
    // Keep the builder itself undecorated. Each exposed handle is a
    // real registration view sharing the builder's route table.
    const target = prefixes.reduce(
      (current, prefix) => basePathMethod.call(current, prefix),
      basePathMethod.call(this.#current, "/"),
    );
    const server = this;
    let lastPath = "/";
    const routeMethods = new Set(["get", "post", "put", "delete", "patch", "head", "options", "query", "all"]);
    const kinds: Record<string, ImperativeKind> = {
      get: "route", post: "route", put: "route", delete: "route",
      patch: "route", head: "route", options: "route", query: "route",
      all: "route", on: "route", route: "route", mount: "route",
      use: "middleware", notFound: "notFound", onError: "error",
    };
    // Decorate a real N-API Stack instance rather than returning a Proxy:
    // native ClassInstance arguments (for route/mount) must remain unwrap-able.
    const prototype = Object.getPrototypeOf(target) as object;
    for (const name of Object.getOwnPropertyNames(prototype)) {
      if (name === "constructor") continue;
      const descriptor = Object.getOwnPropertyDescriptor(prototype, name);
      if (typeof descriptor?.value !== "function") continue;
      Object.defineProperty(target, name, {
        configurable: true,
        writable: true,
        value: (...args: unknown[]) => {
          if (name === "basePath") {
            return server.#stackView([...prefixes, String(args[0])]);
          }
          const kind = kinds[name];
          if (kind !== undefined) {
            const previousPath = lastPath;
            // Middleware registration has its own path scope and must
            // never change the implicit path used by a later handler-only
            // route registration on this view.
            const nextPath =
              routeMethods.has(name) && typeof args[0] === "string"
                ? args[0]
                : name === "on"
                  ? Array.isArray(args[1]) ? String(args[1][args[1].length - 1] ?? previousPath) : String(args[1] ?? previousPath)
                  : previousPath;
            server.#record(kind, (stack) => {
              const scoped = prefixes.reduce((current, prefix) => current.basePath(prefix), stack);
              const method = (scoped as unknown as Record<string, (...values: unknown[]) => unknown>)[name];
              // Rehydrate the view-local implicit path when a chained
              // registration omits its path after a generation swap.
              if (routeMethods.has(name) && typeof args[0] !== "string") {
                (scoped as unknown as { get(path: string): Stack }).get(previousPath);
              }
              method!.apply(scoped, args);
            });
            lastPath = nextPath;
            return target;
          }
          const scoped = prefixes.reduce((current, prefix) => current.basePath(prefix), server.#current);
          const method = (scoped as unknown as Record<string, (...values: unknown[]) => unknown>)[name];
          const result = method!.apply(scoped, args);
          return result === scoped ? target : result;
        },
      });
    }
    return target;
  }

  /** Stable delegating handle; registrations always target the latest generation. */
  get stack(): Stack {
    return (this.#stackHandle ??= this.#stackView([]));
  }

  override get version(): bigint {
    return Object.getOwnPropertyDescriptor(NativeServer.prototype, "version")?.get?.call(this) as bigint;
  }

  #publish(): void {
    // The overlay's current Stack owns a builder separate from the
    // listener's ActiveSlot after reload. Publish every imperative
    // mutation through the listener, not only explicit reloads.
    (this as unknown as { replaceStack(stack: Stack): number }).replaceStack(this.#current);
  }

  #record(kind: ImperativeKind, apply: (stack: Stack) => void): this {
    apply(this.#current);
    this.#imperative.push({ kind, apply });
    this.#publish();
    return this;
  }

  get(...args: Parameters<Stack["get"]>): this {
    return this.#record("route", (stack) => stack.get(...args));
  }
  post(...args: Parameters<Stack["post"]>): this {
    return this.#record("route", (stack) => stack.post(...args));
  }
  put(...args: Parameters<Stack["put"]>): this {
    return this.#record("route", (stack) => stack.put(...args));
  }
  delete(...args: Parameters<Stack["delete"]>): this {
    return this.#record("route", (stack) => stack.delete(...args));
  }
  patch(...args: Parameters<Stack["patch"]>): this {
    return this.#record("route", (stack) => stack.patch(...args));
  }
  head(...args: Parameters<Stack["head"]>): this {
    return this.#record("route", (stack) => stack.head(...args));
  }
  options(...args: Parameters<Stack["options"]>): this {
    return this.#record("route", (stack) => stack.options(...args));
  }
  query(...args: Parameters<Stack["query"]>): this {
    return this.#record("route", (stack) => stack.query(...args));
  }
  all(...args: Parameters<Stack["all"]>): this {
    return this.#record("route", (stack) => stack.all(...args));
  }
  on(...args: Parameters<Stack["on"]>): this {
    return this.#record("route", (stack) => stack.on(...args));
  }
  use(...args: Parameters<Stack["use"]>): this {
    return this.#record("middleware", (stack) => stack.use(...args));
  }
  route(path: string, sub: Stack): this {
    return this.#record("route", (stack) => stack.route(path, sub));
  }

  /** Prefixed stable Stack view; captured views survive reload. */
  basePath(path: string): Stack {
    return this.#stackView([path]);
  }

  notFound(...args: Parameters<Stack["notFound"]>): this {
    return this.#record("notFound", (stack) => stack.notFound(...args));
  }
  onError(...args: Parameters<Stack["onError"]>): this {
    return this.#record("error", (stack) => stack.onError(...args));
  }

  /** In-process dispatch, no socket. Serverless entry shape. */
  fetch(request: Request, env?: unknown, ctx?: unknown): Promise<Response> {
    return this.#current.fetch(request, env, ctx) as Promise<Response>;
  }

  /** In-process dispatch by path or request, no socket. */
  request(...args: Parameters<Stack["request"]>): Promise<Response> {
    return this.#current.request(...args) as Promise<Response>;
  }

  get url(): string {
    const host =
      this.host.includes(":") && !this.host.startsWith("[") ? `[${this.host}]` : this.host;
    return `http://${host}:${this.port}/`;
  }

  address(): { port: number; host: string } {
    return { port: this.port, host: this.host };
  }

  /** Fresh promise per bind attempt; resolves the bound port. */
  get ready(): Promise<number> {
    return this.#ready;
  }

  #begin(): Promise<number> {
    if (this.#starting !== undefined) return this.#starting;
    if (this.#readySettled) this.#newReady();
    this.#state = "binding";
    const starting = super.start();
    this.#starting = starting;
    starting.then(
      (port) => {
        if (this.#starting === starting) this.#starting = undefined;
        if (this.#state === "binding") this.#state = "listening";
        this.#readySettled = true;
        this.#readyResolve(port);
      },
      (error) => {
        if (this.#starting === starting) this.#starting = undefined;
        if (this.#state === "binding") this.#state = "idle";
        this.#readySettled = true;
        this.#readyReject(error);
      },
    );
    return starting;
  }

  /**
   * Start serving, manually and blocking: binds, then resolves
   * with the bound port only when stopped, or rejects if binding
   * fails. (The raw native start resolves the port at bind.) A second
   * concurrent start rejects; start after listen adopts the
   * listener and blocks; start during stopping waits, then binds
   * a fresh listener generation.
   */
  override async start(): Promise<number> {
    if (this.#stopped !== undefined) {
      throw new Error("server already started");
    }
    if (this.#state === "stopping" && this.#stopping) {
      await this.#stopping;
      return this.start();
    }
    if (this.#state === "idle" && this.#reloadPending > 0) {
      await this.#reloadTail;
      return this.start();
    }
    let resolve!: () => void;
    const promise = new Promise<void>((res) => {
      resolve = res;
    });
    this.#stopped = { promise, resolve };
    let bound = this.port;
    try {
      if (this.#state === "idle" || this.#state === "binding") {
        bound = await this.#begin();
      }
    } catch (error) {
      this.#stopped = undefined;
      throw error;
    }
    await promise;
    return bound;
  }

  /** Stop listening; drains in-flight, resolves blocking start.
   * Idempotent; stop before start is a no-op; stop during binding
   * waits for the bind to settle, then stops. */
  override stop(): Promise<void> {
    if (this.#stopping) return this.#stopping;
    if (this.#reloadPending > 0) {
      return this.#reloadTail.then(() => this.stop());
    }
    if (this.#state === "idle" && this.#stopped === undefined) {
      return Promise.resolve();
    }
    this.#state = "stopping";
    const stopping = (async () => {
      try {
        if (this.#starting) {
          try {
            await this.#starting;
          } catch {
            // Bind failed; nothing to stop.
          }
        }
        await (super.stop as unknown as (ms?: number) => Promise<void>)(this.#options.drainTimeoutMs);
      } finally {
        this.#state = "idle";
        const stopped = this.#stopped;
        this.#stopped = undefined;
        this.#stopping = undefined;
        stopped?.resolve();
      }
    })();
    this.#stopping = stopping;
    return stopping;
  }

  /**
   * Bind without blocking; resolves the bound port. During binding
   * it adopts the in-flight bind; while listening it rejects.
   */
  async listen(
    port?: number | { port?: number; host?: string; hostname?: string },
    host?: string | (() => void),
    callback?: () => void,
  ): Promise<number> {
    if (this.#state === "stopping" && this.#stopping) {
      await this.#stopping;
      return this.listen(port, host, callback);
    }
    if (this.#state === "idle" && this.#reloadPending > 0) {
      await this.#reloadTail;
      return this.listen(port, host, callback);
    }
    const options =
      typeof port === "object" && port !== null ? port : { port, host: undefined };
    const listenHost =
      options.host ?? options.hostname ?? (typeof host === "string" ? host : undefined);
    const done = typeof host === "function" ? host : callback;
    if (this.#state === "listening") throw new Error("server already listening");
    if (this.#state === "binding") {
      const bound = await this.#begin();
      done?.();
      return bound;
    }
    if (options.port !== undefined || listenHost !== undefined) {
      (this as unknown as { configure(p?: number, h?: string): void }).configure(
        options.port,
        listenHost,
      );
    }
    const bound = await this.#begin();
    done?.();
    return bound;
  }

  /** Exact alias for `stop()`. */
  close(callback?: () => void): Promise<void> {
    const stopped = this.stop();
    if (callback) void stopped.then(callback);
    return stopped;
  }

  /**
   * Generation transaction: merge patch against the retained
   * snapshot, compile, publish through the native slot. Keep
   * preserves declarative and imperative entries; Set/Clear
   * replaces/clears the whole field, imperative entries included.
   * Bad patch leaves the old generation serving. Resolves after
   * publish, not drain. Direct-stack servers reject: no overlay
   * base to merge against. Calls during bind/stop queue FIFO; lifecycle
   * changes wait for already-queued reloads to publish.
   */
  async #waitForStableLifecycle(): Promise<void> {
    while (this.#state === "binding" || this.#state === "stopping") {
      const pending =
        this.#state === "binding" ? this.#starting : this.#stopping;
      if (pending) {
        try {
          await pending;
        } catch {
          // The transition has settled; its owner updates #state.
        }
      } else {
        await Promise.resolve();
      }
    }
  }

  #reloadNow(patch: ServeReloadOptions): this {
    checkUnsupported(patch as ServeOptions);
    const host = patch.host ?? patch.hostname;
    const bound = this.#state === "listening";
    if (bound) {
      if (
        (patch.port !== undefined &&
          patch.port !== null &&
          patch.port !== this.port &&
          !(patch.port === 0 && this.#configuredPort === 0)) ||
        (host !== undefined && host !== null && host !== this.host)
      ) {
        throw new TypeError("reload cannot change bound port or host");
      }
    }
    if (patch.port === null || patch.host === null || patch.hostname === null) {
      throw new TypeError("reload cannot clear port or host");
    }
    const merged: ServeOptions = { ...this.#options };
    if (patch.host !== undefined) delete merged.hostname;
    if (patch.hostname !== undefined) delete merged.host;
    for (const [key, value] of Object.entries(patch)) {
      if (value === undefined) continue;
      if (value === null) {
        delete (merged as Record<string, unknown>)[key];
      } else {
        (merged as Record<string, unknown>)[key] = value;
      }
    }
    // Imperative entries of a Set/Clear field are replaced with it.
    const drop = new Set<ImperativeKind>();
    if (patch.routes !== undefined) drop.add("route");
    if (patch.middleware !== undefined) drop.add("middleware");
    if (patch.fetch !== undefined) drop.add("notFound");
    if (patch.error !== undefined) drop.add("error");
    const imperative = this.#imperative.filter((entry) => !drop.has(entry.kind));
    // Compile + replay before publish: failure leaves old serving.
    const compiled = compileServeOptions(merged);
    for (const entry of imperative) entry.apply(compiled);
    (this as unknown as { replaceStack(stack: Stack): number }).replaceStack(compiled);
    if (!bound && (patch.port !== undefined || host !== undefined)) {
      (this as unknown as { configure(p?: number, h?: string): void }).configure(
        patch.port ?? undefined,
        host ?? undefined,
      );
    }
    if (patch.port !== undefined && patch.port !== null) this.#configuredPort = patch.port;
    this.#options = merged;
    this.#imperative = imperative;
    this.#current = compiled;
    return this;
  }

  /**
   * Generation transaction. Calls made during Binding or Stopping
   * wait for that lifecycle transition, then commit in call order.
   * The returned promise resolves after publication, not drain.
   */
  #enqueueReload(patch: ServeReloadOptions): Promise<this> {
    this.#reloadPending += 1;
    const operation = this.#reloadTail.then(async () => {
      await this.#waitForStableLifecycle();
      return this.#reloadNow(patch);
    });
    this.#reloadTail = operation.then(
      () => {
        this.#reloadPending -= 1;
      },
      () => {
        this.#reloadPending -= 1;
      },
    );
    return operation;
  }

  reload(patch: ServeReloadOptions): Promise<this> {
    if (this.#direct) {
      return Promise.reject(
        new Error("reload needs an overlay config base; direct-stack server has none"),
      );
    }
    if (
      this.#state === "binding" ||
      this.#state === "stopping" ||
      this.#reloadPending > 0
    ) {
      return this.#enqueueReload(patch);
    }
    try {
      // Publish synchronously while the lifecycle is known to be stable;
      // callers can immediately stop/rebind without overtaking this reload.
      return Promise.resolve(this.#reloadNow(patch));
    } catch (error) {
      return Promise.reject(error);
    }
  }
}

/**
 * Serve declarative options: compile and start listening
 * immediately — `start()` called for you, without blocking.
 * `ready` is the authoritative bind-failure channel; no unhandled
 * rejection. Serverless entrypoints use `new Server(...)`.
 */
export function serve(options: ServeOptions = {}): Server {
  checkUnsupported(options);
  const server = new Server(options);
  void server.start().catch(() => undefined);
  return server;
}

// `stack.serve(options)` returns the overlay Server (direct-stack
// origin: reload throws, registration publishes generations).
net.Stack.prototype.serve = function serve(this: Stack, options?: ServeOptions) {
  return new Server(this, options);
} as unknown as typeof net.Stack.prototype.serve;
