import { expect, test } from "vite-plus/test";
import { BlockList, SocketAddress, Socket, isGlobalUnicast } from "./main.ts";
import * as native from "../dist/index.js";

test("BlockList address/range/subnet check, Node shape", () => {
  const blockList = new BlockList();
  blockList.addAddress("123.123.123.123");
  blockList.addRange("10.0.0.1", "10.0.0.10");
  blockList.addSubnet("8592:757c:efae:4e45::", 64, "ipv6");
  expect(blockList.check("123.123.123.123")).toBe(true);
  expect(blockList.check("10.0.0.3")).toBe(true);
  expect(blockList.check("222.111.111.222")).toBe(false);
  // IPv6 notation for IPv4 addresses works.
  expect(blockList.check("::ffff:7b7b:7b7b", "ipv6")).toBe(true);
  expect(blockList.check("::ffff:123.123.123.123", "ipv6")).toBe(true);
  expect(blockList.size).toBe(3);
  expect(blockList.rules).toContain("Address: IPv4 123.123.123.123");
  expect(BlockList.isBlockList(blockList)).toBe(true);
  expect(BlockList.isBlockList({})).toBe(false);
});

test("BlockList CIDR, PRIVATE_RANGES, removal, JSON round-trip", () => {
  const blockList = new BlockList();
  blockList.addCIDRs(BlockList.PRIVATE_RANGES);
  expect(blockList.check("10.0.0.1")).toBe(true);
  expect(blockList.check("127.0.0.1")).toBe(true);
  expect(blockList.check("::1", "ipv6")).toBe(true);
  expect(blockList.check("8.8.8.8")).toBe(false);
  const restored = new BlockList();
  restored.fromJSON(blockList.toJSON());
  expect(restored.size).toBe(blockList.size);
  expect(restored.check("192.168.1.1")).toBe(true);
  blockList.removeCIDR("10.0.0.0/8");
  expect(blockList.check("10.0.0.1")).toBe(false);
  blockList.clear();
  expect(blockList.size).toBe(0);
});

test("BlockList validation matches Node errors", () => {
  const blockList = new BlockList();
  expect(() => blockList.addAddress("::1")).toThrow(/Invalid socket address/);
  expect(() => blockList.addRange("10.0.0.10", "10.0.0.1")).toThrow(/must come before/);
  expect(() => blockList.addSubnet("10.0.0.0", 33)).toThrow(/out of range/);
  expect(() => blockList.addCIDR("10.0.0.0")).toThrow(/prefix length/);
  expect(blockList.check("bogus")).toBe(false);
});

test("SocketAddress defaults, parse, validation", () => {
  const address = new SocketAddress();
  expect([address.address, address.family, address.port, address.flowlabel]).toEqual([
    "127.0.0.1",
    "ipv4",
    0,
    0,
  ]);
  expect(new SocketAddress({ family: "ipv6" }).address).toBe("::");
  expect(SocketAddress.parse("1.2.3.4:1234")?.port).toBe(1234);
  expect(SocketAddress.parse("[1::1]:1234")?.address).toBe("1::1");
  expect(SocketAddress.parse("bogus")).toBeUndefined();
  // Node accepts and drops an IPv6 zone id.
  expect(new SocketAddress({ address: "fe80::1%eth0", family: "ipv6" }).address).toBe("fe80::1");
  expect(SocketAddress.parse("fe80::1%eth0")?.address).toBe("fe80::1");
  expect(SocketAddress.parse("[fe80::1%eth0]:1234")?.port).toBe(1234);
  const zoned = new BlockList();
  zoned.addAddress("fe80::1%eth0", "ipv6");
  expect(zoned.check("fe80::1", "ipv6")).toBe(true);
  expect(zoned.check("fe80::1%eth0", "ipv6")).toBe(true);
  expect(SocketAddress.parse("fe80::1%eth0:1234")).toBeUndefined();
  expect(() => new SocketAddress({ address: "::1" })).toThrow(/Invalid socket address/);
  expect(() => new SocketAddress({ port: 70000 })).toThrow(/65536/);
  const blockList = new BlockList();
  blockList.addAddress(new SocketAddress({ address: "::1", family: "ipv6" }));
  expect(blockList.check(new SocketAddress({ address: "::1", family: "ipv6" }))).toBe(true);
});

test("Socket blockList option rejects blocked outbound connect", async () => {
  const server = new native.net.NetServer();
  const port = await server.listen(0, "127.0.0.1");
  try {
    const blockList = new BlockList();
    blockList.addAddress("127.0.0.1");
    const blocked = new native.net.Socket({ blockList });
    await expect(blocked.connect(port, "127.0.0.1")).rejects.toThrow(/blocked by blockList/);
    const allowed = new native.net.Socket({ blockList: new BlockList() });
    await allowed.connect(port, "127.0.0.1");
    await allowed.destroy();
  } finally {
    await server.close();
  }
});

test("fromJSON malformed keeps rules; wrong blockList type throws", () => {
  const blockList = new BlockList();
  blockList.addAddress("10.0.0.5");
  expect(() => blockList.fromJSON("{not json")).toThrow(/Invalid blockList JSON/);
  expect(() => blockList.fromJSON(["bogus"])).toThrow();
  expect(blockList.check("10.0.0.5")).toBe(true);
  expect(blockList.size).toBe(1);
  expect(() => new Socket({ blockList: {} as never })).toThrow(/ERR_INVALID_ARG_TYPE/);
  expect(() => new Socket({ blockList: "x" as never })).toThrow(/ERR_INVALID_ARG_TYPE/);
});
test("NON_PUBLIC_RANGES + isGlobalUnicast SSRF deny set", () => {
  expect(BlockList.NON_PUBLIC_RANGES).toContain("0.0.0.0/8");
  expect(BlockList.NON_PUBLIC_RANGES).toContain("100.64.0.0/10");
  expect(BlockList.NON_PUBLIC_RANGES).toContain("64:ff9b::/96");
  for (const cidr of [
    "::/96",
    "192.88.99.0/24",
    "100:0:0:1::/64",
    "2001:10::/28",
    "2001:2::/48",
    "2001:20::/28",
    "2001:30::/28",
  ]) {
    expect(BlockList.NON_PUBLIC_RANGES).toContain(cidr);
  }
  // Mapped judged by embedded IPv4, no blanket ::ffff:0:0/96 entry.
  expect(BlockList.NON_PUBLIC_RANGES).not.toContain("::ffff:0:0/96");
  expect(Object.isFrozen(BlockList.NON_PUBLIC_RANGES)).toBe(true);
  for (const ip of [
    "0.0.0.1",
    "100.64.0.1",
    "::",
    "::127.0.0.1",
    "::ffff:127.0.0.1",
    "169.254.169.254",
    "192.88.99.1",
    "100:0:0:1::1",
    "2001:10::1",
    "2001:2::1",
    "2001:20::1",
    "2001:30::1",
  ]) {
    expect(isGlobalUnicast(ip)).toBe(false);
  }
  // NAT64 / 6to4 embed an IPv4 a gateway would translate to:
  // excluded outright, public embedded address included.
  for (const ip of [
    "64:ff9b::7f00:1",
    "64:ff9b::808:808",
    "64:ff9b:1::7f00:1",
    "64:ff9b:1::808:808",
    "2002:7f00:1::",
    "2002:808:808::",
  ]) {
    expect(isGlobalUnicast(ip)).toBe(false);
  }
  expect(isGlobalUnicast("8.8.8.8")).toBe(true);
  expect(isGlobalUnicast("::ffff:8.8.8.8")).toBe(true);
  expect(isGlobalUnicast("bogus")).toBe(false);
});

test("BlockList removal accepts mapped and IPv4 spellings", () => {
  const a = new BlockList();
  a.addAddress("::ffff:1.2.3.4", "ipv6");
  a.addAddress("1.2.3.4"); // canonical dedupe
  expect(a.size).toBe(1);
  a.removeAddress("1.2.3.4");
  expect(a.size).toBe(0);
  expect(a.check("::ffff:1.2.3.4", "ipv6")).toBe(false);

  const b = new BlockList();
  b.addAddress("1.2.3.4");
  b.removeAddress("::ffff:1.2.3.4", "ipv6");
  expect(b.size).toBe(0);

  const c = new BlockList();
  c.addRange("::ffff:10.0.0.1", "::ffff:10.0.0.10", "ipv6");
  c.removeRange("10.0.0.1", "10.0.0.10");
  expect(c.size).toBe(0);

  const d = new BlockList();
  d.addCIDR("::ffff:10.0.0.0/104");
  d.removeCIDR("10.0.0.0/8");
  expect(d.size).toBe(0);

  const e = new BlockList();
  e.addSubnet("10.0.0.0", 8);
  e.removeSubnet("::ffff:10.0.0.0", 104, "ipv6");
  expect(e.size).toBe(0);
});
