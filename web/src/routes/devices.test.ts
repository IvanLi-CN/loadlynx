import { beforeEach, expect, test, vi } from "vitest";

import { HttpApiError } from "../api/client.ts";
import type { FastStatusView } from "../api/types.ts";
import type * as DevdClientModule from "../devd/client.ts";
import {
  classifyDevdNetworkFailure,
  DevdApiError,
  type DevdNetworkFailureKind,
} from "../devd/client.ts";
import {
  getOverviewTopRightDetail,
  resolveDevdBridgeBind,
  resolveLanScanError,
} from "./devices.tsx";

vi.mock("../devd/client.ts", async (importOriginal) => {
  const actual = await importOriginal<typeof DevdClientModule>();
  return { ...actual, classifyDevdNetworkFailure: vi.fn() };
});

beforeEach(() => {
  vi.mocked(classifyDevdNetworkFailure).mockReset();
});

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

const devdUrl = "http://127.0.0.1:30180";
const devdBind = "127.0.0.1:30180";
const networkError = new DevdApiError({
  status: 0,
  code: "NETWORK_ERROR",
  message: "Failed to fetch",
});
const networkOptions = {
  url: devdUrl,
  bind: devdBind,
  message: "Failed to fetch",
};

const lanScanErrorCases: Array<{
  name: string;
  error: DevdApiError;
  kind?: DevdNetworkFailureKind;
  isDevdLoopbackPage?: boolean;
  expectedKey: string;
  expectedOptions?: Record<string, string>;
}> = [
  {
    name: "missing subnet",
    error: new DevdApiError({
      status: 400,
      code: "lan_scan_no_subnet",
      message: "no subnet",
    }),
    expectedKey: "devices.scanNoSubnet",
  },
  {
    name: "unsupported 404",
    error: new DevdApiError({ status: 404, message: "devd HTTP 404" }),
    expectedKey: "devices.scanDevdUnsupported",
  },
  {
    name: "unsupported 405",
    error: new DevdApiError({ status: 405, message: "devd HTTP 405" }),
    expectedKey: "devices.scanDevdUnsupported",
  },
  {
    name: "interface enumeration unavailable",
    error: new DevdApiError({
      status: 503,
      code: "lan_scan_unavailable",
      message: "interface enumeration failed",
    }),
    expectedKey: "devices.scanDevdInterfaceUnavailable",
  },
  {
    name: "scan client unavailable",
    error: new DevdApiError({
      status: 503,
      code: "lan_scan_client_unavailable",
      message: "client build failed",
    }),
    expectedKey: "devices.scanDevdClientUnavailable",
  },
  {
    name: "browser blocked",
    error: networkError,
    kind: "cors_blocked",
    expectedKey: "devices.scanDevdOriginBlocked",
    expectedOptions: networkOptions,
  },
  {
    name: "loopback unreachable",
    error: networkError,
    kind: "unreachable",
    isDevdLoopbackPage: true,
    expectedKey: "devices.scanDevdUnavailable",
    expectedOptions: networkOptions,
  },
  {
    name: "hosted unreachable or blocked",
    error: networkError,
    kind: "unreachable",
    expectedKey: "devices.scanDevdUnavailableOrBlocked",
    expectedOptions: networkOptions,
  },
  {
    name: "reachable but request failed",
    error: networkError,
    kind: "reachable",
    expectedKey: "devices.scanFailed",
    expectedOptions: { message: "Failed to fetch" },
  },
  {
    name: "unsupported devd",
    error: networkError,
    kind: "unsupported",
    expectedKey: "devices.scanDevdUnsupported",
  },
];

test.each(lanScanErrorCases)("LAN scan error: $name", async ({
  error,
  kind,
  isDevdLoopbackPage = false,
  expectedKey,
  expectedOptions,
}) => {
  const t = vi.fn((key: string) => key);
  const classify = vi.mocked(classifyDevdNetworkFailure);
  if (kind) {
    classify.mockResolvedValue(kind);
  }

  await expect(
    resolveLanScanError(error, {
      t,
      devdUrl,
      devdBind,
      isDevdLoopbackPage,
    }),
  ).resolves.toBe(expectedKey);

  if (kind) {
    expect(classify).toHaveBeenCalledWith(devdUrl);
  } else {
    expect(classify).not.toHaveBeenCalled();
  }
  if (expectedOptions) {
    expect(t).toHaveBeenLastCalledWith(expectedKey, expectedOptions);
  } else {
    expect(t).toHaveBeenLastCalledWith(expectedKey);
  }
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
