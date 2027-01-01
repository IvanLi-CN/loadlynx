import { expect, test } from "vitest";

import {
  targetAddressSpaceForHostname,
  targetAddressSpaceForUrl,
  withTargetAddressSpace,
} from "./local-network.ts";

test.each([
  ["192.168.31.216", "local"],
  ["10.0.0.5", "local"],
  ["172.16.4.2", "local"],
  ["172.31.255.254", "local"],
  ["169.254.1.9", "local"],
  ["loadlynx-d68638.local", "local"],
  ["127.0.0.1", "loopback"],
  ["localhost", "loopback"],
  ["[::1]", "loopback"],
  ["fc00::1", "local"],
] as const)("classifies %s as %s", (hostname, expected) => {
  expect(targetAddressSpaceForHostname(hostname)).toBe(expected);
});

test.each([
  "loadlynx.ivanli.cc",
  "203.0.113.5",
  "172.32.0.1",
  "example.com",
] as const)("does not classify %s as local or loopback", (hostname) => {
  expect(targetAddressSpaceForHostname(hostname)).toBeUndefined();
});

test("declares targetAddressSpace for LAN and loopback requests only", () => {
  const lanInit = withTargetAddressSpace(
    "http://192.168.31.216/api/v1/identity",
    {
      method: "GET",
    },
  );
  expect(lanInit).toMatchObject({
    method: "GET",
    targetAddressSpace: "local",
  });

  const loopbackInit = withTargetAddressSpace(
    "http://127.0.0.1:30180/api/v1/devices",
  );
  expect(loopbackInit).toMatchObject({ targetAddressSpace: "loopback" });

  const publicInit = withTargetAddressSpace(
    "https://loadlynx.ivanli.cc/version.json",
    {
      method: "GET",
    },
  );
  expect(publicInit).toEqual({ method: "GET" });
  expect(publicInit).not.toHaveProperty("targetAddressSpace");

  expect(
    targetAddressSpaceForUrl("http://loadlynx-d68638.local/api/v1/identity"),
  ).toBe("local");
});
