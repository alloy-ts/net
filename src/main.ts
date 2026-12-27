// All NAPI exports live under the `net` namespace (#[napi(namespace = "net")]).
// Top-level names are re-exported for compatibility, except where a Web/Node
// facade below already owns the name (Request, Response, File, Blob, fetch,
// Socket, createNetServer, connectSocket).
import { net } from "../dist/index.js";
import { Server, serve } from "./serve.ts";

export { net, __napiBindingTarget } from "../dist/index.js";
export { streamSSE } from "./streaming.ts";
export type { SSEEventInit, SSEStream, SSECContext } from "./streaming.ts";
// Application defines, stack routes, server listens, client calls.
// Server is the listener hosting a stack — not an alias. The
// exported Server is the overlay class (serve.ts) extending the
// captured native listener: `new Server(stackOrHandler, options?)`,
// not listening until listen()/start().
export const Stack = net.Stack;
export const { RegExpRouter, TrieRouter, SmartRouter, AbortFlag, FileRoot, FileRootSource } = net;
export type Stack = net.Stack;
export type FileRoot = InstanceType<typeof net.FileRoot>;
export type FileRootSource = InstanceType<typeof net.FileRootSource>;
export { createIo, RootedFileCapability } from "./io.ts";
export type { FileUri, FileStat, ByteRange, BlobSource, LazyBlob, LazyFile, FileCapability, HttpsCapability, GitHttpsCapability, IoOptions, Io } from "./io.ts";
export { parseSourceUri, resolveSliceSteps, SourceUriError } from "./source-uri.ts";
export type { ParsedSourceUri, ParsedFileSource, ParsedHttpsSource, ParsedGitHttpsSource, SourceUriErrorCode, SliceStep, ResolvedByteRange } from "./source-uri.ts";
export { Client } from "./client.ts";
export type { ClientOptions } from "./client.ts";
// Declarative overlay: serve(options) compiles routes into a Stack
// hosted by a Server. Also on the namespace.
export { Server, serve, compileServeOptions } from "./serve.ts";
export type {
  RouteValue,
  ServeErrorHandler,
  ServeHandler,
  ServeOptions,
  ServeContext,
  ServeReloadOptions,
} from "./serve.ts";
Object.assign(net, { serve, Server });
export type RegExpRouter = net.RegExpRouter;
export type TrieRouter = net.TrieRouter;
export type SmartRouter = net.SmartRouter;
export type AbortFlag = net.AbortFlag;
export type BlobPropertyBag = net.BlobPropertyBag;
export type DeleteOptions = net.DeleteOptions;
export type HeaderPair = net.HeaderPair;

// Web facades are defined in Rust (src/web.rs) as subclasses of the global
// built-ins; this file only re-exports them and names their types.
const web = net.web();
export const { Request, Response, File, Blob, Headers, fetch } = web;
export type Request = InstanceType<typeof web.Request>;
export type Response = InstanceType<typeof web.Response>;
export type File = InstanceType<typeof web.File>;
export type Blob = InstanceType<typeof web.Blob>;
export type Headers = InstanceType<typeof web.Headers>;
export type RequestInit = globalThis.RequestInit;
export type RequestOpts = globalThis.RequestInit & { type?: string };
export type ResponseInit = globalThis.ResponseInit;
// Node adapters preserve EventEmitter, stream, callback, and error semantics.
// `net` is this package's namespace, so Node's is `nodeNet`.
export * as nodeNet from "node:net";
export * as http from "node:http";
export * as fs from "node:fs";
export {
  Socket,
  Server as NetServer,
  createServer as createNetServer,
  connect as connectSocket,
} from "node:net";
export {
  IncomingMessage,
  ServerResponse,
  Server as HttpServer,
  createServer as createHttpServer,
} from "node:http";
