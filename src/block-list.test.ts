import { expect, test } from "vite-plus/test";
import { BlockList, SocketAddress } from "./main.ts";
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
  expect(SocketAddress.parse("bogus")).toBeNull();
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
