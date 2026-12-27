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
// servers have no overlay base and reload throws.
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
        const fn = adaptValue(handler) as never;
        // Only HTTP route verbs are Stack convenience methods. Arbitrary
        // method names (including "use" or "fire") must be registered as
        // protocol methods, never invoked as JavaScript object properties.
        const routeVerbs = new Set([
          "GET", "POST", "PUT", "DELETE", "PATCH", "HEAD", "OPTIONS", "QUERY", "ALL",
        ]);
        if (routeVerbs.has(verb)) {
          const lower = verb.toLowerCase() as keyof Stack;
          (stack[lower] as (path: string, handler: never) => void).call(stack, path, fn);
        } else {
          stack.on(verb as never, path as never, fn);
        }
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
  #state: Lifecycle = "idle";
  #starting: Promise<number> | undefined;
  #stopping: Promise<void> | undefined;
  #stopped: { promise: Promise<void>; resolve: () => void } | undefined;
  #ready: Promise<number>;
  #readyResolve!: (port: number) => void;
  #readyReject!: (error: unknown) => void;
  #readySettled = false;
  #stackHandle: { generation: Stack; view: Stack } | undefined;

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
      : options;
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

  /** Stable registration handle; its writes always target the current generation. */
  get stack(): Stack {
    if (this.#stackHandle?.generation === this.#current) {
      return this.#stackHandle.view;
    }
    const view = this.#trackedView([]);
    this.#stackHandle = { generation: this.#current, view };
    return view;
  }

  #trackedView(prefixes: string[]): Stack {
    const routeMethods = new Set([
      "get", "post", "put", "delete", "patch", "head", "options", "query", "all", "on",
    ]);
    const kinds: Record<string, ImperativeKind> = {
      get: "route", post: "route", put: "route", delete: "route",
      patch: "route", head: "route", options: "route", query: "route",
      all: "route", on: "route", route: "route",
      use: "middleware", notFound: "notFound", onError: "error",
    };
    let generation = this.#current;
    let live = prefixes.reduce((current, prefix) => current.basePath(prefix), generation);
    let lastPath = "/";
    // During reload each recorded operation receives the same candidate
    // stack. Reuse its view so implicit route-path state survives replay.
    const replayViews = new WeakMap<Stack, { view: Stack; lastPath: string }>();
    const applyOperation = (stack: Stack, method: string, args: unknown[]): void => {
      let state = replayViews.get(stack);
      if (!state) {
        state = {
          view: prefixes.reduce((current, prefix) => current.basePath(prefix), stack),
          lastPath: "/",
        };
      }
      const callArgs = [...args];
      if (routeMethods.has(method)) {
        const pathIndex = method === "on" ? 1 : 0;
        if (typeof callArgs[pathIndex] === "string") {
          state.lastPath = String(callArgs[pathIndex]);
        } else if (method !== "on") {
          callArgs.unshift(state.lastPath);
        }
      }
      const target = state.view as unknown as Record<string, (...values: unknown[]) => Stack>;
      state.view = target[method](...callArgs);
      // The native Stack's use() updates its own implicit path. In the
      // Server overlay, middleware scope is independent of route chaining.
      if (method === "use") state.view = state.view.use(state.lastPath);
      replayViews.set(stack, state);
    };
    const proxy = new Proxy(live, {
      get: (target, property) => {
        if (property === "basePath") {
          return (path: string) => this.#trackedView([...prefixes, path]);
        }
        if (typeof property !== "string" || !(property in kinds)) {
          const value = Reflect.get(target, property, target);
          return typeof value === "function" ? value.bind(target) : value;
        }
        return (...args: unknown[]) => {
          if (generation !== this.#current) {
            generation = this.#current;
            live = prefixes.reduce((current, prefix) => current.basePath(prefix), generation);
            // Restore only the implicit path state; the current generation
            // already contains this handle's earlier registrations.
            live = live.use(lastPath);
          }
          const callArgs = [...args];
          if (routeMethods.has(property)) {
            const pathIndex = property === "on" ? 1 : 0;
            if (typeof callArgs[pathIndex] === "string") {
              lastPath = String(callArgs[pathIndex]);
            } else if (property !== "on") {
              callArgs.unshift(lastPath);
            }
          }
          const targetView = live as unknown as Record<string, (...values: unknown[]) => Stack>;
          live = targetView[property](...callArgs);
          if (property === "use") live = live.use(lastPath);
          const kind = kinds[property]!;
          const recordedArgs = [...args];
          this.#imperative.push({
            kind,
            apply: (stack) => applyOperation(stack, property, recordedArgs),
          });
          this.#publish();
          return proxy;
        };
      },
    });
    return proxy as Stack;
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
    // Do not retain a failed operation: reload replays this log, so a
    // rejected registration must not poison every subsequent generation.
    apply(this.#current);
    this.#publish();
    this.#imperative.push({ kind, apply });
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

  /** Prefixed stable Stack view; every write is recorded on this Server. */
  basePath(path: string): Stack {
    return this.#trackedView([path]);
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
    const starting = super.start() as unknown as Promise<number>;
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
   * only when stopped, or rejects if binding fails. A second
   * concurrent start rejects; start after listen adopts the
   * listener and blocks; start during stopping waits, then binds
   * a fresh listener generation.
   */
  override async start(): Promise<void> {
    if (this.#stopped !== undefined) {
      throw new Error("server already started");
    }
    if (this.#state === "stopping" && this.#stopping) {
      await this.#stopping;
      return this.start();
    }
    let resolve!: () => void;
    const promise = new Promise<void>((res) => {
      resolve = res;
    });
    this.#stopped = { promise, resolve };
    try {
      if (this.#state === "idle" || this.#state === "binding") await this.#begin();
    } catch (error) {
      this.#stopped = undefined;
      throw error;
    }
    await promise;
  }

  /** Stop listening; drains in-flight, resolves blocking start.
   * Idempotent; stop before start is a no-op; stop during binding
   * waits for the bind to settle, then stops. */
  override stop(): Promise<void> {
    if (this.#stopping) return this.#stopping;
    if (this.#state === "idle" && this.#stopped === undefined) {
      return Promise.resolve();
    }
    this.#state = "stopping";
    const stopping = (async () => {
      if (this.#starting) {
        try {
          await this.#starting;
        } catch {
          // Bind failed; nothing to stop.
        }
      }
      await super.stop();
      this.#state = "idle";
      const stopped = this.#stopped;
      this.#stopped = undefined;
      this.#stopping = undefined;
      stopped?.resolve();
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
   * publish, not drain. Direct-stack servers throw: no overlay
   * base to merge against. Reload during bind/stop transition
   * throws instead of racing the binding.
   */
  reload(patch: ServeReloadOptions): this {
    if (this.#direct) {
      throw new Error(
        "reload needs an overlay config base; direct-stack server has none",
      );
    }
    if (this.#state === "binding" || this.#state === "stopping") {
      throw new Error("reload during bind/stop transition");
    }
    checkUnsupported(patch as ServeOptions);
    const host = patch.host ?? patch.hostname;
    const bound = this.#state === "listening";
    if (bound) {
      if (
        (patch.port !== undefined &&
          patch.port !== null &&
          patch.port !== this.port) ||
        (host !== undefined && host !== null && host !== this.host)
      ) {
        throw new TypeError("reload cannot change bound port or host");
      }
    }
    if (patch.port === null || patch.host === null || patch.hostname === null) {
      throw new TypeError("reload cannot clear port or host");
    }
    const merged: ServeOptions = { ...this.#options };
    // Keep one canonical host value in the retained snapshot. Otherwise a
    // hostname-only patch can conflict with the old host on the next reload.
    if (merged.host === undefined && merged.hostname !== undefined) {
      merged.host = merged.hostname;
    }
    delete merged.hostname;
    for (const [key, value] of Object.entries(patch)) {
      if (value === undefined) continue;
      if (key === "hostname") {
        if (value !== null) merged.host = value as string;
        continue;
      }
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
    this.#options = merged;
    this.#imperative = imperative;
    this.#current = compiled;
    return this;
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
