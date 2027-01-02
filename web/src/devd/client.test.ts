import { expect, test, vi } from "vitest";

import {
  __testDevdJson,
  __testMockDevd,
  buildDevdCompatBaseUrl,
  classifyDevdNetworkFailure,
  DevdApiError,
  scanDevdLanDevices,
} from "./client.ts";

test("mock devd rejects unsupported routes instead of returning fake success", () => {
  expect(() => __testMockDevd("/api/v1/unknown")).toThrow(DevdApiError);
  expect(() => __testMockDevd("/api/v1/unknown")).toThrow(
    "Unsupported mock devd route: /api/v1/unknown",
  );
});

test("mock devd keeps supported scan route available", () => {
  const response = __testMockDevd<{ devices: Array<{ id: string }> }>(
    "/api/v1/devices/scan",
  );

  expect(response.devices.length).toBeGreaterThan(0);
  expect(response.devices[0]?.id).toBe("mock-loadlynx-devd");
});

test("mock devd maps invalid request bodies into DevdApiError", () => {
  expect(() =>
    __testMockDevd("/api/v1/serial/lease", {
      method: "POST",
      body: "{",
    }),
  ).toThrow(DevdApiError);
  expect(() =>
    __testMockDevd("/api/v1/serial/lease", {
      method: "POST",
      body: "{",
    }),
  ).toThrow("Invalid mock JSON body for /api/v1/serial/lease");
});

test("mock devd rejects non-object JSON bodies", () => {
  expect(() =>
    __testMockDevd("/api/v1/serial/lease", {
      method: "POST",
      body: "123",
    }),
  ).toThrow(DevdApiError);
  expect(() =>
    __testMockDevd("/api/v1/serial/lease", {
      method: "POST",
      body: "123",
    }),
  ).toThrow(
    "Mock devd request body for /api/v1/serial/lease must be a JSON object",
  );
});

test("buildDevdCompatBaseUrl maps invalid base URLs into DevdApiError", () => {
  expect(() =>
    buildDevdCompatBaseUrl({
      baseUrl: "::not-a-url::",
      deviceId: "digital-aabbcc",
    }),
  ).toThrow(DevdApiError);
  expect(() =>
    buildDevdCompatBaseUrl({
      baseUrl: "::not-a-url::",
      deviceId: "digital-aabbcc",
    }),
  ).toThrow("Invalid devd base URL: ::not-a-url::");
});

test("devd client declares loopback target address space", async () => {
  const originalFetch = globalThis.fetch;
  const calls: Array<{ input: RequestInfo | URL; init?: RequestInit }> = [];
  globalThis.fetch = async (input, init) => {
    calls.push({ input, init });
    return new Response(JSON.stringify({ subnets: [], devices: [] }), {
      status: 200,
      headers: { "Content-Type": "application/json" },
    });
  };

  try {
    await scanDevdLanDevices("http://127.0.0.1:30180");

    expect(calls).toHaveLength(1);
    expect(calls[0]?.input).toBe("http://127.0.0.1:30180/api/v1/lan/scan");
    expect(calls[0]?.init).toMatchObject({
      method: "POST",
      targetAddressSpace: "loopback",
    });
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test("devd client maps scan timeouts into NETWORK_ERROR", async () => {
  vi.useFakeTimers();
  const originalFetch = globalThis.fetch;
  let aborted = 0;
  globalThis.fetch = (_input, init) =>
    new Promise<Response>((_resolve, reject) => {
      init?.signal?.addEventListener("abort", () => {
        aborted += 1;
        reject(new DOMException("aborted", "AbortError"));
      });
    });

  try {
    const request = scanDevdLanDevices("http://127.0.0.1:30180").catch(
      (error: unknown) => error,
    );
    await vi.runAllTimersAsync();
    const error = await request;
    expect(aborted).toBe(1);
    expect(error).toBeInstanceOf(DevdApiError);
    expect(error).toMatchObject({
      code: "NETWORK_ERROR",
      message: expect.stringContaining("timed out after"),
    });
  } finally {
    globalThis.fetch = originalFetch;
    vi.useRealTimers();
  }
});

test("devd client forwards the caller abort signal for LAN scans", async () => {
  const originalFetch = globalThis.fetch;
  const controller = new AbortController();
  globalThis.fetch = (_input, init) =>
    new Promise<Response>((_resolve, reject) => {
      init?.signal?.addEventListener("abort", () =>
        reject(new DOMException("aborted", "AbortError")),
      );
    });

  try {
    const request = scanDevdLanDevices(
      "http://127.0.0.1:30180",
      controller.signal,
    ).catch((error: unknown) => error);
    controller.abort();
    const error = await request;
    expect(error).toBeInstanceOf(DevdApiError);
    expect(error).toMatchObject({ code: "NETWORK_ERROR" });
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test.each([
  ["reachable", false, false],
  ["cors_blocked", true, false],
  ["unreachable", true, true],
] as const)("classifies devd network failure as %s", async (expected, corsFails, noCorsFails) => {
  const calls: Array<RequestInit | undefined> = [];
  const fetchImpl = (async (_input: RequestInfo | URL, init?: RequestInit) => {
    calls.push(init);
    const isNoCors = init?.mode === "no-cors";
    if ((isNoCors && noCorsFails) || (!isNoCors && corsFails)) {
      throw new TypeError("Failed to fetch");
    }
    return new Response(
      JSON.stringify({ ok: true, capabilities: ["lan_scan"] }),
      { status: 200 },
    );
  }) as typeof fetch;

  await expect(
    classifyDevdNetworkFailure("http://127.0.0.1:30180", fetchImpl),
  ).resolves.toBe(expected);
  expect(calls).toHaveLength(corsFails ? 2 : 1);
  if (corsFails) {
    expect(calls[1]).toMatchObject({ mode: "no-cors" });
  }
});

test("classifies devd network failure as unsupported without lan_scan capability", async () => {
  const fetchImpl = (async () =>
    new Response(JSON.stringify({ ok: true }), {
      status: 200,
    })) as typeof fetch;

  await expect(
    classifyDevdNetworkFailure("http://127.0.0.1:30180", fetchImpl),
  ).resolves.toBe("unsupported");
});

test("devd health probes time out instead of hanging", async () => {
  vi.useFakeTimers();
  try {
    let aborted = 0;
    const fetchImpl = ((_input: RequestInfo | URL, init?: RequestInit) =>
      new Promise<Response>((_resolve, reject) => {
        init?.signal?.addEventListener("abort", () => {
          aborted += 1;
          reject(new DOMException("aborted", "AbortError"));
        });
      })) as typeof fetch;
    const result = classifyDevdNetworkFailure(
      "http://127.0.0.1:30180",
      fetchImpl,
    );
    await vi.runAllTimersAsync();
    await expect(result).resolves.toBe("unreachable");
    expect(aborted).toBe(2);
  } finally {
    vi.useRealTimers();
  }
});

test("devd client maps invalid JSON into DevdApiError", async () => {
  const originalFetch = globalThis.fetch;
  globalThis.fetch = async () =>
    new Response("not-json", {
      status: 200,
      headers: { "Content-Type": "application/json" },
    });

  try {
    await expect(
      __testDevdJson("http://127.0.0.1:30180", "/api/v1/devices/scan"),
    ).rejects.toMatchObject({
      name: "DevdApiError",
      status: 200,
      code: "INVALID_JSON",
      message: "Invalid JSON from /api/v1/devices/scan",
    });
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test("devd client maps fetch failures into NETWORK_ERROR", async () => {
  const originalFetch = globalThis.fetch;
  globalThis.fetch = async () => {
    throw new TypeError("fetch failed");
  };

  try {
    await expect(
      __testDevdJson("http://127.0.0.1:30180", "/api/v1/devices/scan"),
    ).rejects.toMatchObject({
      name: "DevdApiError",
      status: 0,
      code: "NETWORK_ERROR",
      message: "fetch failed",
    });
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test("devd client maps error envelopes into DevdApiError", async () => {
  const originalFetch = globalThis.fetch;
  globalThis.fetch = async () =>
    new Response(
      JSON.stringify({
        error: {
          code: "UNSUPPORTED_OPERATION",
          message: "devd route disabled",
        },
      }),
      {
        status: 404,
        headers: { "Content-Type": "application/json" },
      },
    );

  try {
    await expect(
      __testDevdJson("http://127.0.0.1:30180", "/api/v1/devices/scan"),
    ).rejects.toMatchObject({
      name: "DevdApiError",
      status: 404,
      code: "UNSUPPORTED_OPERATION",
      message: "devd route disabled",
    });
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test("devd client maps empty non-2xx responses into DevdApiError", async () => {
  const originalFetch = globalThis.fetch;
  globalThis.fetch = async () => new Response(null, { status: 404 });

  try {
    await expect(
      __testDevdJson("http://127.0.0.1:30180", "/api/v1/lan/scan"),
    ).rejects.toMatchObject({
      name: "DevdApiError",
      status: 404,
      code: undefined,
      message: "devd HTTP 404",
    });
  } finally {
    globalThis.fetch = originalFetch;
  }
});
