import { expect, test, vi } from "vitest";

import { HttpApiError } from "../api/client.ts";
import type { FastStatusView } from "../api/types.ts";
import { DevdApiError } from "../devd/client.ts";
import {
  getOverviewTopRightDetail,
  resolveDevdBridgeBind,
  resolveLanScanError,
} from "./devices.tsx";

function t(key: string): string {
  const translations: Record<string, string> = {
    "overview.checkingRequest": "Probing /api/v1/identity",
    "overview.networkRetry": "Network error, retrying automatically.",
    "overview.offline": "Offline",
  };
  return translations[key] ?? key;
}

function makeHttpError(input: {
  status: number;
  code: string;
  message?: string;
}): HttpApiError {
  return new HttpApiError({
    status: input.status,
    code: input.code,
    message: input.message ?? input.code,
    retryable: false,
    details: null,
  });
}

test("overview top-right detail hides raw endpoint while identity loads", () => {
  expect(
    getOverviewTopRightDetail({
      t,
      status: undefined,
      statusError: null,
      identityError: null,
      identityLoading: true,
      linkValue: "Checking",
      protectionValue: "Pending",
      fallbackDetail: "mock://demo-1",
    }),
  ).toBe("Probing /api/v1/identity");
});

test("overview top-right detail hides raw endpoint on network identity failure", () => {
  expect(
    getOverviewTopRightDetail({
      t,
      status: undefined,
      statusError: null,
      identityError: makeHttpError({
        status: 0,
        code: "NETWORK_ERROR",
      }),
      identityLoading: false,
      linkValue: "Offline",
      protectionValue: "Pending",
      fallbackDetail: "http://192.168.0.20",
    }),
  ).toBe("Network error, retrying automatically.");
});

test("overview top-right detail prioritizes live status summary", () => {
  expect(
    getOverviewTopRightDetail({
      t,
      status: {} as FastStatusView,
      statusError: null,
      identityError: null,
      identityLoading: false,
      linkValue: "Link up",
      protectionValue: "All clear",
      fallbackDetail: "No live identity",
    }),
  ).toBe("Link up · All clear");
});

test("LAN scan errors distinguish subnet, browser blocking, and unreachable devd", async () => {
  const t = vi.fn((key: string) => key);
  const baseOptions = {
    t,
    devdUrl: "http://127.0.0.1:30180",
    devdBind: "127.0.0.1:30180",
    isDevdLoopbackPage: false,
  };

  await expect(
    resolveLanScanError(
      new DevdApiError({
        status: 400,
        code: "lan_scan_no_subnet",
        message: "no subnet",
      }),
      baseOptions,
    ),
  ).resolves.toBe("devices.scanNoSubnet");
  expect(t).toHaveBeenLastCalledWith("devices.scanNoSubnet");

  await expect(
    resolveLanScanError(
      new DevdApiError({ status: 404, message: "devd HTTP 404" }),
      baseOptions,
    ),
  ).resolves.toBe("devices.scanDevdUnsupported");
  expect(t).toHaveBeenLastCalledWith("devices.scanDevdUnsupported");

  await expect(
    resolveLanScanError(
      new DevdApiError({ status: 405, message: "devd HTTP 405" }),
      baseOptions,
    ),
  ).resolves.toBe("devices.scanDevdUnsupported");
  expect(t).toHaveBeenLastCalledWith("devices.scanDevdUnsupported");

  await expect(
    resolveLanScanError(
      new DevdApiError({
        status: 503,
        code: "lan_scan_unavailable",
        message: "interface enumeration failed",
      }),
      baseOptions,
    ),
  ).resolves.toBe("devices.scanDevdInterfaceUnavailable");
  expect(t).toHaveBeenLastCalledWith("devices.scanDevdInterfaceUnavailable");

  await expect(
    resolveLanScanError(
      new DevdApiError({
        status: 503,
        code: "lan_scan_client_unavailable",
        message: "client build failed",
      }),
      baseOptions,
    ),
  ).resolves.toBe("devices.scanDevdClientUnavailable");
  expect(t).toHaveBeenLastCalledWith("devices.scanDevdClientUnavailable");

  const networkError = new DevdApiError({
    status: 0,
    code: "NETWORK_ERROR",
    message: "Failed to fetch",
  });

  await expect(
    resolveLanScanError(networkError, {
      ...baseOptions,
      classifyNetworkFailure: async () => "cors_blocked",
    }),
  ).resolves.toBe("devices.scanDevdOriginBlocked");
  expect(t).toHaveBeenLastCalledWith("devices.scanDevdOriginBlocked", {
    url: "http://127.0.0.1:30180",
    bind: "127.0.0.1:30180",
    message: "Failed to fetch",
  });

  await expect(
    resolveLanScanError(networkError, {
      ...baseOptions,
      isDevdLoopbackPage: true,
      classifyNetworkFailure: async () => "unreachable",
    }),
  ).resolves.toBe("devices.scanDevdUnavailable");
  expect(t).toHaveBeenLastCalledWith("devices.scanDevdUnavailable", {
    url: "http://127.0.0.1:30180",
    bind: "127.0.0.1:30180",
    message: "Failed to fetch",
  });

  await expect(
    resolveLanScanError(networkError, {
      ...baseOptions,
      classifyNetworkFailure: async () => "unreachable",
    }),
  ).resolves.toBe("devices.scanDevdUnavailableOrBlocked");
  expect(t).toHaveBeenLastCalledWith("devices.scanDevdUnavailableOrBlocked", {
    url: "http://127.0.0.1:30180",
    bind: "127.0.0.1:30180",
    message: "Failed to fetch",
  });

  await expect(
    resolveLanScanError(networkError, {
      ...baseOptions,
      classifyNetworkFailure: async () => "reachable",
    }),
  ).resolves.toBe("devices.scanFailed");
  expect(t).toHaveBeenLastCalledWith("devices.scanFailed", {
    message: "Failed to fetch",
  });

  await expect(
    resolveLanScanError(networkError, {
      ...baseOptions,
      classifyNetworkFailure: async () => "unsupported",
    }),
  ).resolves.toBe("devices.scanDevdUnsupported");
  expect(t).toHaveBeenLastCalledWith("devices.scanDevdUnsupported");
});

test("devd bridge bind normalizes localhost and rejects non-IP hosts", () => {
  expect(resolveDevdBridgeBind("http://localhost:30180")).toBe(
    "127.0.0.1:30180",
  );
  expect(resolveDevdBridgeBind("http://127.0.0.1:30180")).toBe(
    "127.0.0.1:30180",
  );
  expect(resolveDevdBridgeBind("http://[::1]:30180")).toBe("[::1]:30180");
  expect(resolveDevdBridgeBind("http://devd.local:30180")).toBe(
    "127.0.0.1:30180",
  );
});
