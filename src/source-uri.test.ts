import { describe, expect, test } from "vite-plus/test";
import { parseSourceUri, SourceUriError, resolveSliceSteps } from "./source-uri.ts";

describe("parseSourceUri adversarial vectors", () => {
  test.each([
    "file:///tmp/a%20b",
    "https://example.test/a?x=1",
    "https://example.test?x=1",
    "git+https://example.test/org/repo.git#ref=main&path=src/lib.rs",
  ])("accepts %s", (uri) => expect(() => parseSourceUri(uri)).not.toThrow());
  test.each([
    "ftp://example.test/a",
    "file://remote/tmp/a",
    "file:///tmp/%2e%2e/secret",
    "https://user:pass@example.test/a",
    "https://example.test/%2fetc",
    "https://example.test/%5cwindows",
    "https://example.test/%zz",
    "https://example.test/?q=%zz",
    "https://example.test/?q=%00",
    "https://example.test/a/%2e%2e/secret",
    "git+https://example.test/org/repo.git#path=../secret",
    "git+https://example.test/org/repo.git#path=a%2fb",
    "git+https://example.test/org/repo.git#path=a&path=b",
    "git+https://example.test/org/repo.git#path=a&unknown=x",
    "git+https://example.test/org/repo.git#ref=bad..ref&path=a",
    "git+https://example.test//org/repo.git#path=a",
    "https://example.test:99999/a",
    "https://example.test:0/a",
    "https://example.test./a",
    "https://éxample.test/a",
    "https://999.999.999.999/a",
    "git+https://example.test/org/repo.git#ref=main",
    "file:///tmp/a#fragment",
  ])("rejects hostile URI %s", (uri) => expect(() => parseSourceUri(uri)).toThrow(SourceUriError));
  test("decodes once only", () => {
    const parsed = parseSourceUri("file:///tmp/a%252Fb");
    expect(parsed.scheme).toBe("file");
    if (parsed.scheme === "file") expect(parsed.path).toBe("/tmp/a%2Fb");
  });
});

describe("resolveSliceSteps", () => {
  test.each([
    [
      100,
      [
        { start: 10, end: 80 },
        { start: 5, end: 15 },
      ],
      { start: 15, end: 25 },
    ],
    [10, [{ start: -3 }], { start: 7, end: 10 }],
    [10, [{ start: 8, end: 2 }], { start: 8, end: 8 }],
    [10, [{ start: 99 }], { start: 10, end: 10 }],
    [10, [{ start: 2, end: 2 }], { start: 2, end: 2 }],
    [0, [], { start: 0, end: 0 }],
  ] as const)("resolves size=%s steps=%j", (size, steps, expected) =>
    expect(resolveSliceSteps(size, steps)).toEqual(expected),
  );
  test.each([
    [-1, []],
    [Number.MAX_SAFE_INTEGER + 1, []],
    [10, [{ start: Number.NaN }]],
    [10, [{ end: Number.POSITIVE_INFINITY }]],
  ])("rejects invalid size/offset", (size, steps) =>
    expect(() => resolveSliceSteps(size, steps)).toThrow(RangeError),
  );
});
