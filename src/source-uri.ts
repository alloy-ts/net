/** Pure LazyFile source URI parsing and Blob-style range resolution. */
export type SourceUriErrorCode =
  | "INVALID_URI"
  | "UNSUPPORTED_SCHEME"
  | "INVALID_AUTHORITY"
  | "INVALID_PATH"
  | "INVALID_GIT_URI";
export class SourceUriError extends Error {
  constructor(
    readonly code: SourceUriErrorCode,
    message: string,
  ) {
    super(message);
    this.name = "SourceUriError";
  }
}
export interface ParsedFileSource {
  readonly scheme: "file";
  readonly url: URL;
  readonly path: string;
}
export interface ParsedHttpsSource {
  readonly scheme: "https";
  readonly url: URL;
}
export interface ParsedGitHttpsSource {
  readonly scheme: "git+https";
  readonly repository: URL;
  readonly ref: string | undefined;
  readonly path: string;
}
export type ParsedSourceUri = ParsedFileSource | ParsedHttpsSource | ParsedGitHttpsSource;
const fail = (code: SourceUriErrorCode, message: string): never => {
  throw new SourceUriError(code, message);
};
function hasMalformedEscape(value: string): boolean {
  return /%(?![0-9a-fA-F]{2})/.test(value);
}

function decodeComponent(raw: string, code: SourceUriErrorCode): string {
  if (/%(?![0-9a-fA-F]{2})/.test(raw)) return fail(code, "malformed percent escape");
  let value: string;
  try {
    value = decodeURIComponent(raw);
  } catch {
    return fail(code, "invalid UTF-8 or percent escape");
  }
  if (value.includes("\0") || /[\u0001-\u001f\u007f]/.test(value))
    return fail(code, "control character in URI component");
  return value;
}

/** Inspect raw path before WHATWG URL parsing can normalize dot segments. */
function validateRawPath(raw: string, code: SourceUriErrorCode, absolute: boolean): string[] {
  if (raw.includes("\\") || raw.includes("\0") || /%2f|%5c/i.test(raw))
    return fail(code, "ambiguous path separator");
  if (absolute && !raw.startsWith("/")) return fail(code, "path must be absolute");
  const parts = raw.split("/").map((part) => decodeComponent(part, code));
  if (parts.some((part) => part === "." || part === ".."))
    return fail(code, "dot path components are forbidden");
  return parts;
}

function validAuthority(authority: string): boolean {
  if (
    !authority ||
    authority.includes("@") ||
    authority.includes("%") ||
    authority.includes("\\") ||
    /[\s\u0000-\u001f\u007f]/.test(authority)
  )
    return false;
  let host: string;
  let port: string | undefined;
  if (authority.startsWith("[")) {
    const close = authority.indexOf("]");
    if (close < 0) return false;
    host = authority.slice(1, close);
    const suffix = authority.slice(close + 1);
    if (suffix && !suffix.startsWith(":")) return false;
    port = suffix ? suffix.slice(1) : undefined;
    try {
      new URL(`https://${authority}/`);
    } catch {
      return false;
    }
  } else {
    if ((authority.match(/:/g) ?? []).length > 1) return false;
    const colon = authority.lastIndexOf(":");
    host = colon < 0 ? authority : authority.slice(0, colon);
    port = colon < 0 ? undefined : authority.slice(colon + 1);
    if (
      !host ||
      host.startsWith(".") ||
      host.endsWith(".") ||
      host
        .split(".")
        .some(
          (label) =>
            !label ||
            label.startsWith("-") ||
            label.endsWith("-") ||
            !/^[A-Za-z0-9-]+$/.test(label),
        )
    )
      return false;
  }
  return port === undefined || (/^\d+$/.test(port) && Number(port) > 0 && Number(port) <= 65535);
}

function validGitRef(ref: string): boolean {
  return (
    !!ref &&
    !ref.startsWith("-") &&
    !ref.startsWith("/") &&
    !ref.endsWith("/") &&
    !ref.endsWith(".") &&
    !ref.includes("..") &&
    !ref.includes("@{") &&
    !/[ ~^:?*[\\\u0000-\u0020\u007f]/.test(ref) &&
    ref.split("/").every((part) => !!part && !part.startsWith(".") && !part.endsWith(".lock"))
  );
}

function parseGitFragment(fragment: string): { ref: string | undefined; path: string } {
  let ref: string | undefined;
  let path: string | undefined;
  if (!fragment) return fail("INVALID_GIT_URI", "Git URI requires #path=");
  for (const pair of fragment.split("&")) {
    if (!pair) return fail("INVALID_GIT_URI", "empty Git fragment parameter");
    const eq = pair.indexOf("=");
    if (eq <= 0) return fail("INVALID_GIT_URI", "invalid Git fragment parameter");
    const rawKey = pair.slice(0, eq);
    const rawValue = pair.slice(eq + 1);
    if (/%2f|%5c/i.test(rawValue))
      return fail("INVALID_GIT_URI", "encoded separator in Git fragment");
    const key = decodeComponent(rawKey, "INVALID_GIT_URI");
    const value = decodeComponent(rawValue, "INVALID_GIT_URI");
    if (key === "path") {
      if (path !== undefined) return fail("INVALID_GIT_URI", "duplicate path parameter");
      path = value;
    } else if (key === "ref") {
      if (ref !== undefined || !validGitRef(value))
        return fail("INVALID_GIT_URI", "invalid or duplicate ref");
      ref = value;
    } else return fail("INVALID_GIT_URI", "unknown Git fragment parameter");
  }
  if (path === undefined || !path || path.startsWith("/") || path.includes("\\"))
    return fail("INVALID_GIT_URI", "Git URI requires one relative path");
  if (path.split("/").some((part) => !part || part === "." || part === ".."))
    return fail("INVALID_GIT_URI", "invalid Git path component");
  return { ref, path };
}

export function parseSourceUri(input: string | URL): ParsedSourceUri {
  const raw = typeof input === "string" ? input : input.href;
  if (
    !raw ||
    raw.trim() !== raw ||
    /[\u0000-\u0020\u007f]/.test(raw) ||
    hasMalformedEscape(raw) ||
    /%00/i.test(raw)
  )
    return fail("INVALID_URI", "empty URI, malformed escape, or whitespace/control character");
  const match = /^([a-z][a-z0-9+.-]*):/i.exec(raw);
  if (!match) return fail("INVALID_URI", "URI scheme is required");
  const scheme = match[1].toLowerCase();

  if (scheme === "file") {
    const m = /^file:\/\/([^/?#]*)(\/[^?#]*)$/i.exec(raw);
    if (!m || m[1] !== "")
      return fail("INVALID_AUTHORITY", "file URI requires empty authority and absolute path");
    const parts = validateRawPath(m[2], "INVALID_PATH", true);
    let url: URL;
    try {
      url = new URL(raw);
    } catch {
      return fail("INVALID_URI", "invalid file URI");
    }
    if (url.protocol !== "file:" || url.host || url.search || url.hash)
      return fail("INVALID_AUTHORITY", "file authority, query, and fragment are forbidden");
    return Object.freeze({ scheme: "file", url, path: "/" + parts.slice(1).join("/") });
  }

  if (scheme === "https") {
    const m = /^https:\/\/([^/?#]+)(\/[^?#]*)?(?:\?[^#]*)?(?:#.*)?$/i.exec(raw);
    if (!m) return fail("INVALID_URI", "invalid HTTPS URI");
    if (!validAuthority(m[1])) return fail("INVALID_AUTHORITY", "invalid HTTPS authority");
    validateRawPath(m[2] ?? "/", "INVALID_PATH", true);
    const query = raw.match(/\?([^#]*)/)?.[1];
    if (query !== undefined) decodeComponent(query, "INVALID_URI");
    let url: URL;
    try {
      url = new URL(raw);
    } catch {
      return fail("INVALID_URI", "invalid HTTPS URI");
    }
    if (url.protocol !== "https:" || !url.hostname || url.username || url.password)
      return fail("INVALID_AUTHORITY", "invalid HTTPS authority");
    return Object.freeze({ scheme: "https", url });
  }

  if (scheme === "git+https") {
    const hash = raw.indexOf("#");
    if (hash < 0 || raw.indexOf("#", hash + 1) >= 0)
      return fail("INVALID_GIT_URI", "Git URI requires exactly one fragment");
    const repositoryRaw = raw.slice("git+".length, hash);
    const authorityMatch = /^https:\/\/([^/?#]+)(\/[^?#]*)$/i.exec(repositoryRaw);
    if (!authorityMatch || !validAuthority(authorityMatch[1]))
      return fail("INVALID_AUTHORITY", "invalid Git HTTPS repository authority");
    const repoParts = validateRawPath(authorityMatch[2], "INVALID_GIT_URI", true);
    if (repoParts.length < 3 || repoParts.slice(1).some((part) => !part))
      return fail(
        "INVALID_GIT_URI",
        "repository path must include owner and repository without empty components",
      );
    const { ref, path } = parseGitFragment(raw.slice(hash + 1));
    let repository: URL;
    try {
      repository = new URL(repositoryRaw);
    } catch {
      return fail("INVALID_GIT_URI", "invalid Git repository URL");
    }
    if (
      repository.protocol !== "https:" ||
      !repository.hostname ||
      repository.username ||
      repository.password ||
      repository.search ||
      repository.hash
    ) {
      return fail("INVALID_AUTHORITY", "invalid Git HTTPS repository URL");
    }
    return Object.freeze({ scheme: "git+https", repository, ref, path });
  }
  return fail("UNSUPPORTED_SCHEME", "unsupported source URI scheme: " + scheme);
}

export interface SliceStep {
  readonly start?: number;
  readonly end?: number;
}
export interface ResolvedByteRange {
  readonly start: number;
  readonly end: number;
}

function offset(value: number | undefined, fallback: number): number {
  if (value === undefined) return fallback;
  if (!Number.isFinite(value) || !Number.isSafeInteger(Math.trunc(value)))
    throw new RangeError("slice offset must be finite and safely representable");
  return Math.trunc(value);
}

/** Resolve nested Blob.slice() steps; each step is relative to the prior view. */
export function resolveSliceSteps(size: number, steps: readonly SliceStep[]): ResolvedByteRange {
  if (!Number.isSafeInteger(size) || size < 0)
    throw new RangeError("source size must be a non-negative safe integer");
  let base = 0;
  let length = size;
  for (const step of steps) {
    const rawStart = offset(step.start, 0);
    const rawEnd = offset(step.end, length);
    const start = rawStart < 0 ? Math.max(length + rawStart, 0) : Math.min(rawStart, length);
    const end = rawEnd < 0 ? Math.max(length + rawEnd, 0) : Math.min(rawEnd, length);
    // Blob.slice() returns an empty range at the normalized start if end < start.
    const nextEnd = Math.max(start, end);
    base += start;
    if (!Number.isSafeInteger(base) || base > size)
      throw new RangeError("slice range arithmetic overflow");
    length = nextEnd - start;
  }
  const end = base + length;
  if (!Number.isSafeInteger(end) || end > size)
    throw new RangeError("slice range arithmetic overflow");
  return Object.freeze({ start: base, end });
}
