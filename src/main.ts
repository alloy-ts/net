// All NAPI exports live under the `net` namespace (#[napi(namespace = "net")]).
// Top-level names are re-exported for compatibility, except where a Web/Node
// facade below already owns the name (Request, Response, File, Blob, fetch,
// Socket, createNetServer, connectSocket).
import { net } from "../dist/index.js";

export { net, __napiBindingTarget } from "../dist/index.js";
export const {
  Server,
  RegExpRouter,
  TrieRouter,
  SmartRouter,
  AbortFlag,
  fsReadFile,
  fsReadFileSync,
  fsWriteFile,
  fsWriteFileSync,
  fsExistsSync,
  fsUnlinkSync,
  fsMkdirSync,
  fsRmdirSync,
} = net;
export type Server = net.Server;
export type RegExpRouter = net.RegExpRouter;
export type TrieRouter = net.TrieRouter;
export type SmartRouter = net.SmartRouter;
export type AbortFlag = net.AbortFlag;
export type BlobPropertyBag = net.BlobPropertyBag;
export type DeleteOptions = net.DeleteOptions;
export type HeaderPair = net.HeaderPair;

export { Request, Headers, fetch } from "./request.ts";
export type { RequestOpts, RequestInit } from "./request.ts";
export { Response } from "./response.ts";
export type { ResponseInit } from "./response.ts";
export { File, Blob } from "./fs/file.ts";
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
