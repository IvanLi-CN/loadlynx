import { expect, test } from "vitest";

import { withTargetAddressSpace } from "./local-network.ts";

test.each([
  ["http://192.168.31.216", "local"],
  ["http://10.0.0.5", "local"],
  ["http://172.16.4.2", "local"],
  ["http://172.31.255.254", "local"],
  ["http://169.254.1.9", "local"],
  ["http://loadlynx-d68638.local", "local"],
  ["http://127.0.0.1", "loopback"],
  ["http://localhost", "loopback"],
  ["http://[::1]", "loopback"],
  ["http://[fc00::1]", "local"],
] as const)("classifies %s as %s", (url, expected) => {
  expect(withTargetAddressSpace(url)).toMatchObject({
    targetAddressSpace: expected,
  });
});

test.each([
  "https://loadlynx.ivanli.cc/version.json",
  "http://203.0.113.5",
  "http://172.32.0.1",
  "http://127.example.com",
  "http://127.0.0.1.evil.com",
  "https://example.com",
] as const)("does not classify %s as local or loopback", (url) => {
  expect(withTargetAddressSpace(url)).not.toHaveProperty("targetAddressSpace");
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
    withTargetAddressSpace("http://loadlynx-d68638.local/api/v1/identity"),
  ).toMatchObject({ targetAddressSpace: "local" });
});
