import { withTargetAddressSpace } from "../lib/local-network.ts";

const TAB_ID =
  typeof crypto !== "undefined" && "randomUUID" in crypto
    ? crypto.randomUUID()
    : `tab-${Math.random().toString(16).slice(2)}`;

export { TAB_ID };

export const ENABLE_MOCK = import.meta.env.VITE_ENABLE_MOCK_BACKEND !== "false";

export const ENABLE_MOCK_DEVTOOLS =
  import.meta.env.VITE_ENABLE_MOCK_DEVTOOLS === "true" ||
  (import.meta.env.DEV &&
    import.meta.env.VITE_ENABLE_MOCK_DEVTOOLS !== "false");

export const ENABLE_APP_DEVTOOLS =
  import.meta.env.VITE_ENABLE_APP_DEVTOOLS === "true";

export function isMockBaseUrl(baseUrl: string): boolean {
  if (!baseUrl) {
    return false;
  }
  const normalized = baseUrl.trim().toLowerCase();
  return normalized.startsWith("mock://");
}

export function makeApiUrl(baseUrl: string, path: string): URL {
  const base = new URL(baseUrl);
  const url = new URL(path, base);
  base.searchParams.forEach((value, key) => {
    if (!url.searchParams.has(key)) {
      url.searchParams.append(key, value);
    }
  });
  return url;
}

export function isDevdCompatBaseUrl(baseUrl: string): boolean {
  if (!baseUrl || isMockBaseUrl(baseUrl)) {
    return false;
  }
  try {
    const url = new URL(baseUrl);
    return Boolean(
      url.searchParams.get("device_id") && url.searchParams.get("lease_id"),
    );
  } catch {
    return false;
  }
}

function isLoopbackHostname(hostname: string): boolean {
  return (
    hostname === "localhost" ||
    hostname === "127.0.0.1" ||
    hostname === "[::1]" ||
    hostname === "::1"
  );
}

export function isDevdLoopbackPageOrigin(origin: string): boolean {
  try {
    const url = new URL(origin);
    return (
      url.protocol === "http:" &&
      url.port.length > 0 &&
      isLoopbackHostname(url.hostname)
    );
  } catch {
    return false;
  }
}

export function isLoopbackPageOrigin(origin: string): boolean {
  try {
    const url = new URL(origin);
    return (
      (url.protocol === "http:" || url.protocol === "https:") &&
      isLoopbackHostname(url.hostname)
    );
  } catch {
    return false;
  }
}

export function supportsBackupWifiCredentials(baseUrl: string): boolean {
  if (!baseUrl) {
    return false;
  }
  if (isMockBaseUrl(baseUrl)) {
    return true;
  }
  if (typeof window === "undefined") {
    return true;
  }
  return isDevdCompatBaseUrl(baseUrl)
    ? isDevdLoopbackPageOrigin(window.location.origin)
    : isLoopbackPageOrigin(window.location.origin);
}

const DEVICE_HTTP_TIMEOUT_MS = 15_000;
const DEVICE_QUEUE_WAIT_TIMEOUT_MS = 15_000;

export function isStorybookRuntime(): boolean {
  return globalThis.__LOADLYNX_STORYBOOK__ === true;
}

export interface HttpApiErrorInit {
  status: number;
  code?: string;
  message: string;
  retryable?: boolean;
  details?: unknown;
}

export class HttpApiError extends Error {
  readonly status: number;
  readonly code?: string;
  readonly retryable?: boolean;
  readonly details?: unknown;

  constructor(init: HttpApiErrorInit) {
    super(init.message);
    this.name = "HttpApiError";
    this.status = init.status;
    this.code = init.code;
    this.retryable = init.retryable;
    this.details = init.details;
  }
}

export function isHttpApiError(error: unknown): error is HttpApiError {
  return error instanceof HttpApiError;
}

interface ErrorEnvelope {
  error?: {
    code?: string;
    message?: string;
    retryable?: boolean;
    details?: unknown;
  };
}

function mapHttpError(status: number, data: unknown): HttpApiError {
  const envelope = (data ?? {}) as ErrorEnvelope;
  const inner = envelope.error ?? {};

  const code =
    typeof inner.code === "string" && inner.code.length > 0
      ? inner.code
      : undefined;
  const message =
    typeof inner.message === "string" && inner.message.length > 0
      ? inner.message
      : `HTTP ${status}`;
  const retryable =
    typeof inner.retryable === "boolean"
      ? inner.retryable
      : status >= 500 || status === 0;

  return new HttpApiError({
    status,
    code,
    message,
    retryable,
    details: inner.details ?? data,
  });
}

const deviceQueues = new Map<string, Promise<unknown>>();

function makeDeviceTimeoutError(code: string, message: string): HttpApiError {
  return new HttpApiError({
    status: 0,
    code,
    message,
    retryable: true,
    details: null,
  });
}

async function waitForDeviceQueueTurn(
  baseUrl: string,
  tail: Promise<unknown>,
): Promise<void> {
  let timeout: ReturnType<typeof globalThis.setTimeout> | undefined;
  try {
    await Promise.race([
      tail.catch(() => undefined),
      new Promise<never>((_, reject) => {
        timeout = globalThis.setTimeout(() => {
          reject(
            makeDeviceTimeoutError(
              "QUEUE_WAIT_TIMEOUT",
              `Request queue for ${baseUrl} did not advance within ${DEVICE_QUEUE_WAIT_TIMEOUT_MS}ms`,
            ),
          );
        }, DEVICE_QUEUE_WAIT_TIMEOUT_MS);
      }),
    ]);
  } finally {
    if (timeout !== undefined) {
      globalThis.clearTimeout(timeout);
    }
  }
}

function enqueueForDevice<T>(
  baseUrl: string,
  op: () => Promise<T>,
): Promise<T> {
  const tail = deviceQueues.get(baseUrl);
  const next =
    tail === undefined
      ? Promise.resolve().then(() => op())
      : waitForDeviceQueueTurn(baseUrl, tail).then(() => op());

  deviceQueues.set(
    baseUrl,
    next.catch(() => undefined),
  );

  return next;
}

async function httpJson<T>(
  baseUrl: string,
  path: string,
  init?: RequestInit,
): Promise<T> {
  const method = init?.method ?? "GET";

  if (isStorybookRuntime() && !isMockBaseUrl(baseUrl)) {
    throw new Error(
      `[LoadLynx] Real device HTTP is disabled in Storybook. This request tried to call ${method} ${path} with baseUrl="${baseUrl}". Use a mock:// baseUrl instead.`,
    );
  }

  const url = makeApiUrl(baseUrl, path);

  const headers: Record<string, string> = {
    ...(init?.headers as Record<string, string> | undefined),
  };

  headers.Connection ||= "close";

  const hasBody = init?.body !== undefined && init.body !== null;
  if (hasBody || method.toUpperCase() !== "GET") {
    headers["Content-Type"] ||= "application/json";
  }

  let response: Response;
  const controller = new AbortController();
  const timeout = globalThis.setTimeout(() => {
    controller.abort();
  }, DEVICE_HTTP_TIMEOUT_MS);
  try {
    response = await fetch(
      url.toString(),
      withTargetAddressSpace(url, {
        ...init,
        method,
        headers,
        signal: init?.signal ?? controller.signal,
      }),
    );
  } catch (error) {
    if (!init?.signal && controller.signal.aborted) {
      throw makeDeviceTimeoutError(
        "REQUEST_TIMEOUT",
        `Request to ${path} timed out after ${DEVICE_HTTP_TIMEOUT_MS}ms`,
      );
    }
    const message =
      error instanceof Error ? error.message : "Network request failed";
    throw new HttpApiError({
      status: 0,
      code: "NETWORK_ERROR",
      message,
      retryable: true,
      details: null,
    });
  } finally {
    globalThis.clearTimeout(timeout);
  }

  const text = await response.text();
  let data: unknown = null;

  if (text.length > 0) {
    try {
      data = JSON.parse(text) as unknown;
    } catch {
      throw new HttpApiError({
        status: response.status,
        code: "INVALID_JSON",
        message: `Invalid JSON from ${path}`,
        retryable: false,
        details: text.slice(0, 200),
      });
    }
  }

  if (!response.ok) {
    throw mapHttpError(response.status, data);
  }

  return data as T;
}

export async function httpJsonQueued<T>(
  baseUrl: string,
  path: string,
  init?: RequestInit,
): Promise<T> {
  return enqueueForDevice(baseUrl, () => httpJson<T>(baseUrl, path, init));
}

export const __testHttpJsonQueued = httpJsonQueued;
export const __testEnqueueForDevice = enqueueForDevice;
export const __testClearDeviceQueues = () => deviceQueues.clear();
