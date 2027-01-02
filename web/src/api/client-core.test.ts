import { afterEach, expect, test, vi } from "vitest";

import {
  __testClearDeviceQueues,
  __testHttpJsonQueued,
  HttpApiError,
  isDevdCompatBaseUrl,
  supportsBackupWifiCredentials,
} from "./client-core.ts";

afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  __testClearDeviceQueues();
});

test("detects devd compatibility base URLs", () => {
  const baseUrl =
    "http://127.0.0.1:24567/api/compat?device_id=ll-001&lease_id=lease-001";

  expect(isDevdCompatBaseUrl(baseUrl)).toBe(true);
  expect(isDevdCompatBaseUrl("http://192.0.2.55")).toBe(false);
  expect(isDevdCompatBaseUrl("mock://demo-1")).toBe(false);
});

test("devd and direct HTTP URLs support WiFi credential backup reads", () => {
  expect(supportsBackupWifiCredentials("http://192.0.2.55")).toBe(true);
  expect(
    supportsBackupWifiCredentials(
      "http://127.0.0.1:24567/api/compat?device_id=ll-001&lease_id=lease-001",
    ),
  ).toBe(true);
  expect(supportsBackupWifiCredentials("")).toBe(false);
});

test("hosted pages cannot read WiFi credentials from LAN or devd devices", () => {
  vi.stubGlobal("window", {
    location: { origin: "https://loadlynx.ivanli.cc" },
  });

  expect(supportsBackupWifiCredentials("http://192.0.2.55")).toBe(false);
  expect(
    supportsBackupWifiCredentials(
      "http://127.0.0.1:24567/api/compat?device_id=ll-001&lease_id=lease-001",
    ),
  ).toBe(false);

  vi.stubGlobal("window", {
    location: { origin: "http://127.0.0.1:22848" },
  });

  expect(
    supportsBackupWifiCredentials(
      "http://127.0.0.1:24567/api/compat?device_id=ll-001&lease_id=lease-001",
    ),
  ).toBe(true);
});

test("loopback page origin rules match devd and direct-device guards", () => {
  const devdBaseUrl =
    "http://127.0.0.1:24567/api/compat?device_id=ll-001&lease_id=lease-001";

  vi.stubGlobal("window", { location: { origin: "http://localhost" } });
  expect(supportsBackupWifiCredentials("http://192.0.2.55")).toBe(true);
  expect(supportsBackupWifiCredentials(devdBaseUrl)).toBe(false);

  vi.stubGlobal("window", { location: { origin: "https://localhost:5173" } });
  expect(supportsBackupWifiCredentials("http://192.0.2.55")).toBe(true);
  expect(supportsBackupWifiCredentials(devdBaseUrl)).toBe(false);

  vi.stubGlobal("window", {
    location: { origin: "http://192.168.31.10:22848" },
  });
  expect(supportsBackupWifiCredentials("http://192.0.2.55")).toBe(false);
  expect(supportsBackupWifiCredentials(devdBaseUrl)).toBe(false);
});

test("device HTTP requests time out instead of staying pending forever", async () => {
  vi.useFakeTimers();
  vi.spyOn(globalThis, "fetch").mockImplementation(
    (_input: RequestInfo | URL, init?: RequestInit) =>
      new Promise<Response>((_resolve, reject) => {
        init?.signal?.addEventListener("abort", () => {
          reject(new DOMException("aborted", "AbortError"));
        });
      }),
  );

  const request = __testHttpJsonQueued(
    "http://device.local",
    "/api/v1/identity",
  ).catch((error: unknown) => error);

  await vi.advanceTimersByTimeAsync(15_000);

  const error = await request;
  expect(error).toBeInstanceOf(HttpApiError);
  expect(error).toMatchObject({
    code: "REQUEST_TIMEOUT",
    retryable: true,
  });
});

test("device HTTP requests declare local target address space for LAN URLs", async () => {
  const fetchSpy = vi
    .spyOn(globalThis, "fetch")
    .mockResolvedValue(
      new Response(JSON.stringify({ ok: true }), { status: 200 }),
    );

  await __testHttpJsonQueued("http://192.168.31.216", "/api/v1/identity");

  expect(fetchSpy).toHaveBeenCalledWith(
    "http://192.168.31.216/api/v1/identity",
    expect.objectContaining({ targetAddressSpace: "local" }),
  );
});
