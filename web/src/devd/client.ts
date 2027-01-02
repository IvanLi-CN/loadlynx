import { withTargetAddressSpace } from "../lib/local-network.ts";
import type {
  DevdArtifactSelectResponse,
  DevdDevice,
  DevdFlashResponse,
  DevdLanScanResponse,
  DevdLease,
  DevdScanResponse,
  DevdSession,
  DevdTargetKind,
} from "./types.ts";

export const DEFAULT_DEVD_BASE_URL =
  import.meta.env.VITE_LOADLYNX_DEVD_URL ?? "http://127.0.0.1:30180";

const DEVD_HEALTH_TIMEOUT_MS = 3_000;
const DEVD_LAN_SCAN_TIMEOUT_MS = 60_000;

function withTimeoutSignal(
  signal: AbortSignal | null | undefined,
  timeoutMs: number,
): { signal: AbortSignal; cleanup: () => void; didTimeout: () => boolean } {
  const controller = new AbortController();
  let timedOut = false;
  const timeout = globalThis.setTimeout(() => {
    timedOut = true;
    controller.abort();
  }, timeoutMs);
  const onAbort = () => controller.abort();
  if (signal?.aborted) {
    controller.abort();
  } else {
    signal?.addEventListener("abort", onAbort, { once: true });
  }
  return {
    signal: controller.signal,
    cleanup: () => {
      globalThis.clearTimeout(timeout);
      signal?.removeEventListener("abort", onAbort);
    },
    didTimeout: () => timedOut,
  };
}

function isStorybookRuntime(): boolean {
  return globalThis.__LOADLYNX_STORYBOOK__ === true;
}

export function buildDevdCompatBaseUrl(input: {
  baseUrl?: string;
  deviceId: string;
  leaseId?: string;
}): string {
  if (isStorybookRuntime()) {
    return `mock://devd-${input.deviceId}`;
  }

  let url: URL;
  try {
    url = new URL(input.baseUrl ?? DEFAULT_DEVD_BASE_URL);
  } catch {
    throw new DevdApiError({
      status: 400,
      code: "INVALID_REQUEST",
      message: `Invalid devd base URL: ${input.baseUrl ?? DEFAULT_DEVD_BASE_URL}`,
    });
  }
  url.searchParams.set("device_id", input.deviceId);
  if (input.leaseId) {
    url.searchParams.set("lease_id", input.leaseId);
  }
  return url.toString();
}

const MOCK_DEVD_DEVICES: DevdDevice[] = [
  {
    id: "mock-loadlynx-devd",
    display_name: "Mock LoadLynx devd device",
    connection: "connected",
    digital_target: {
      kind: "digital_esp32s3",
      display_name: "Mock ESP32-S3 USB CDC",
      port_path: "mock://esp32s3",
      selector_source: "mock",
    },
    analog_target: {
      kind: "analog_stm32g431",
      display_name: "Mock STM32G431 probe",
      probe_selector: "mock-probe",
      selector_source: "mock",
    },
    lan_endpoint: "mock://devd-lan",
    log_decode: {
      status: "unverified",
      reason: "no artifact selected",
      artifact_id: null,
    },
  },
  {
    id: "digital-aabbcc",
    display_name: "ESP32-S3 USB CDC (/dev/cu.usbmodem-aabbcc)",
    connection: "disconnected",
    digital_target: {
      kind: "digital_esp32s3",
      display_name: "ESP32-S3 USB CDC",
      port_path: "/dev/cu.usbmodem-aabbcc",
      selector_source: "mock serial scan",
    },
    log_decode: {
      status: "unverified",
      reason: "no artifact selected",
      artifact_id: null,
    },
  },
];

export class DevdApiError extends Error {
  readonly status: number;
  readonly code?: string;

  constructor(input: { status: number; code?: string; message: string }) {
    super(input.message);
    this.name = "DevdApiError";
    this.status = input.status;
    this.code = input.code;
  }
}

export const __testStorybookRuntime = isStorybookRuntime;

function parseMockJsonBody(
  path: string,
  init?: RequestInit,
): Record<string, unknown> {
  if (!init?.body) {
    return {};
  }

  try {
    const parsed = JSON.parse(String(init.body)) as unknown;
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
      throw new DevdApiError({
        status: 400,
        code: "INVALID_REQUEST",
        message: `Mock devd request body for ${path} must be a JSON object`,
      });
    }
    return parsed as Record<string, unknown>;
  } catch (error) {
    if (error instanceof DevdApiError) {
      throw error;
    }
    throw new DevdApiError({
      status: 400,
      code: "INVALID_REQUEST",
      message: `Invalid mock JSON body for ${path}`,
    });
  }
}

async function devdJson<T>(
  baseUrl: string,
  path: string,
  init?: RequestInit,
  timeoutMs?: number,
): Promise<T> {
  if (isStorybookRuntime()) {
    return mockDevd<T>(path, init);
  }

  let response: Response;
  const timeout =
    timeoutMs === undefined
      ? undefined
      : withTimeoutSignal(init?.signal, timeoutMs);
  let text: string;
  try {
    const url = new URL(path, baseUrl).toString();
    response = await fetch(
      url,
      withTargetAddressSpace(url, {
        ...init,
        signal: timeout?.signal ?? init?.signal,
        headers: {
          "Content-Type": "application/json",
          ...(init?.headers as Record<string, string> | undefined),
        },
      }),
    );
    text = await response.text();
  } catch (error) {
    if (timeout?.didTimeout()) {
      throw new DevdApiError({
        status: 0,
        code: "NETWORK_ERROR",
        message: `devd request to ${path} timed out after ${timeoutMs}ms`,
      });
    }
    const message =
      error instanceof Error ? error.message : "devd network request failed";
    throw new DevdApiError({
      status: 0,
      code: "NETWORK_ERROR",
      message,
    });
  } finally {
    timeout?.cleanup();
  }

  let data: unknown = null;
  if (text) {
    try {
      data = JSON.parse(text) as unknown;
    } catch {
      throw new DevdApiError({
        status: response.status,
        code: "INVALID_JSON",
        message: `Invalid JSON from ${path}`,
      });
    }
  }
  if (!response.ok) {
    const envelope =
      data && typeof data === "object"
        ? (data as { error?: { message?: string; code?: string } })
        : undefined;
    const message = envelope?.error?.message ?? `devd HTTP ${response.status}`;
    throw new DevdApiError({
      status: response.status,
      code: envelope?.error?.code,
      message,
    });
  }
  return data as T;
}

function mockDevd<T>(path: string, init?: RequestInit): T {
  if (path === "/api/v1/devices/scan") {
    return { devices: MOCK_DEVD_DEVICES } as T;
  }
  if (path === "/api/v1/lan/scan") {
    return {
      subnets: ["192.168.31.0/24"],
      devices: [
        {
          ip: "192.168.31.216",
          base_url: "http://192.168.31.216",
          hostname: "loadlynx-d68638.local",
          identity: {
            device_id: "loadlynx-d68638",
            hostname: "loadlynx-d68638.local",
            short_id: "d68638",
            digital_fw_version: "digital 0.1.0",
            analog_fw_version: "unknown",
            protocol_version: 1,
            uptime_ms: 1234,
            network: {
              ip: "192.168.31.216",
              mac: "b8:f8:62:d6:86:38",
              hostname: "loadlynx-d68638.local",
            },
            capabilities: {
              cc_supported: true,
              cv_supported: true,
              cp_supported: true,
              presets_supported: true,
              preset_count: 5,
              api_version: "2.0.0",
            },
          },
        },
      ],
    } as T;
  }
  if (path === "/api/v1/devices") {
    return { devices: MOCK_DEVD_DEVICES, leases: [] } as T;
  }
  if (path === "/api/v1/serial/lease") {
    const body = parseMockJsonBody(path, init);
    return {
      lease_id: "mock-lease-1",
      device_id: body.device_id ?? "mock-loadlynx-devd",
      identity_device_id: "mock-loadlynx-devd",
      heartbeat_interval_ms: 2000,
      lease_ttl_ms: 8000,
    } as T;
  }
  if (/\/api\/v1\/serial\/lease\/.+/.test(path)) {
    return {
      lease_id: path.split("/").at(-1) ?? "mock-lease-1",
      device_id: "mock-loadlynx-devd",
      identity_device_id: "mock-loadlynx-devd",
      heartbeat_interval_ms: 2000,
      lease_ttl_ms: 8000,
    } as T;
  }
  if (/\/api\/v1\/devices\/.+\/session/.test(path)) {
    return {
      connected: true,
      log_decode: { status: "unverified", reason: "mock session" },
      logs: [
        {
          id: "log-1",
          timestamp: new Date(0).toISOString(),
          level: "info",
          target: "devd",
          message: "mock USB session active",
        },
      ],
      trace: [
        {
          id: "trace-1",
          timestamp: new Date(0).toISOString(),
          direction: "rx",
          summary: "hello",
          payload: { type: "hello", protocol: "loadlynx.cdc.v1" },
        },
      ],
    } as T;
  }
  if (/\/api\/v1\/devices\/.+\/flash/.test(path)) {
    return {
      ok: true,
      dry_run: true,
      action: "flash",
      target_evidence: { device_id: "mock-loadlynx-devd", target: "mock" },
    } as T;
  }
  if (/\/api\/v1\/devices\/.+\/artifact/.test(path)) {
    const body = parseMockJsonBody(path, init);
    return {
      artifact: {
        artifact_id: body.artifact_id ?? "digital-release-aabbcc",
        target: "digital_esp32s3",
      },
      log_decode: {
        status: "unverified",
        reason: "mock artifact",
        artifact_id: body.artifact_id ?? "digital-release-aabbcc",
      },
    } as T;
  }
  throw new DevdApiError({
    status: 404,
    code: "UNSUPPORTED_OPERATION",
    message: `Unsupported mock devd route: ${path}`,
  });
}

export type DevdNetworkFailureKind =
  | "reachable"
  | "cors_blocked"
  | "unreachable"
  | "unsupported";

type FetchLike = (
  input: RequestInfo | URL,
  init?: RequestInit,
) => Promise<Response>;

async function probeDevdHealth(
  fetchImpl: FetchLike,
  url: string,
  init: RequestInit,
  readJson: boolean,
): Promise<{ body: unknown } | null> {
  const timeout = withTimeoutSignal(undefined, DEVD_HEALTH_TIMEOUT_MS);
  try {
    const response = await fetchImpl(
      url,
      withTargetAddressSpace(url, { ...init, signal: timeout.signal }),
    );
    if (!readJson) {
      return { body: null };
    }
    const body = await response.json().catch(() => null);
    return { body };
  } catch {
    return null;
  } finally {
    timeout.cleanup();
  }
}

export async function classifyDevdNetworkFailure(
  baseUrl: string = DEFAULT_DEVD_BASE_URL,
  fetchImpl: FetchLike = globalThis.fetch.bind(globalThis),
): Promise<DevdNetworkFailureKind> {
  let url: string;
  try {
    url = new URL("/health", baseUrl).toString();
  } catch {
    return "unreachable";
  }
  const response = await probeDevdHealth(
    fetchImpl,
    url,
    {
      method: "GET",
      cache: "no-store",
    },
    true,
  );
  if (response) {
    const body = response.body as { capabilities?: unknown } | null;
    return Array.isArray(body?.capabilities) &&
      body.capabilities.includes("lan_scan")
      ? "reachable"
      : "unsupported";
  }
  // Retry without CORS so a reachable server that omits CORS/PNA headers
  // can be distinguished from an unreachable daemon.
  const noCorsResponse = await probeDevdHealth(
    fetchImpl,
    url,
    {
      method: "GET",
      mode: "no-cors",
      cache: "no-store",
    },
    false,
  );
  return noCorsResponse ? "cors_blocked" : "unreachable";
}

export const __testMockDevd = mockDevd;
export const __testDevdJson = devdJson;

export async function scanDevdDevices(
  baseUrl: string = DEFAULT_DEVD_BASE_URL,
): Promise<DevdScanResponse> {
  return devdJson<DevdScanResponse>(baseUrl, "/api/v1/devices/scan", {
    method: "POST",
  });
}

export async function scanDevdLanDevices(
  baseUrl: string = DEFAULT_DEVD_BASE_URL,
  signal?: AbortSignal,
): Promise<DevdLanScanResponse> {
  return devdJson<DevdLanScanResponse>(
    baseUrl,
    "/api/v1/lan/scan",
    { method: "POST", signal },
    DEVD_LAN_SCAN_TIMEOUT_MS,
  );
}

export async function createDevdLease(
  deviceId: string,
  baseUrl: string = DEFAULT_DEVD_BASE_URL,
): Promise<DevdLease> {
  return devdJson<DevdLease>(baseUrl, "/api/v1/serial/lease", {
    method: "POST",
    body: JSON.stringify({ device_id: deviceId }),
  });
}

export async function heartbeatDevdLease(
  leaseId: string,
  baseUrl: string = DEFAULT_DEVD_BASE_URL,
): Promise<DevdLease> {
  return devdJson<DevdLease>(
    baseUrl,
    `/api/v1/serial/lease/${encodeURIComponent(leaseId)}`,
    { method: "POST" },
  );
}

export async function getDevdSession(
  deviceId: string,
  leaseId: string,
  baseUrl: string = DEFAULT_DEVD_BASE_URL,
): Promise<DevdSession> {
  return devdJson<DevdSession>(
    baseUrl,
    `/api/v1/devices/${encodeURIComponent(deviceId)}/session?lease_id=${encodeURIComponent(leaseId)}`,
  );
}

export async function selectDevdArtifact(input: {
  baseUrl?: string;
  deviceId: string;
  manifestPath: string;
  artifactId?: string;
}): Promise<DevdArtifactSelectResponse> {
  return devdJson<DevdArtifactSelectResponse>(
    input.baseUrl ?? DEFAULT_DEVD_BASE_URL,
    `/api/v1/devices/${encodeURIComponent(input.deviceId)}/artifact`,
    {
      method: "POST",
      body: JSON.stringify({
        manifest_path: input.manifestPath,
        artifact_id: input.artifactId || undefined,
      }),
    },
  );
}

export async function flashDevdDevice(input: {
  baseUrl?: string;
  deviceId: string;
  leaseId?: string;
  target: DevdTargetKind;
  artifactId?: string;
  dryRun: boolean;
  confirmationPhrase?: string;
  expectedIdentityDeviceId?: string;
  acknowledgeNonProjectFirmware?: boolean;
}): Promise<DevdFlashResponse> {
  return devdJson<DevdFlashResponse>(
    input.baseUrl ?? DEFAULT_DEVD_BASE_URL,
    `/api/v1/devices/${encodeURIComponent(input.deviceId)}/flash`,
    {
      method: "POST",
      body: JSON.stringify({
        target: input.target,
        artifact_id: input.artifactId || undefined,
        lease_id: input.leaseId || undefined,
        dry_run: input.dryRun,
        confirmation_phrase: input.confirmationPhrase || undefined,
        expected_identity_device_id:
          input.expectedIdentityDeviceId || undefined,
        acknowledge_non_project_firmware:
          input.acknowledgeNonProjectFirmware ?? false,
      }),
    },
  );
}
