import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Link, useRouterState } from "@tanstack/react-router";
import { useEffect, useMemo, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import type { HttpApiError } from "../api/client.ts";
import {
  ENABLE_MOCK_DEVTOOLS,
  getIdentity,
  getWifiStatus,
  isDevdLoopbackPageOrigin,
  isHttpApiError,
} from "../api/client.ts";
import type { ControlView, FastStatusView, Identity } from "../api/types.ts";
import { PageContainer } from "../components/layout/page-container.tsx";
import {
  buildDevdCompatBaseUrl,
  classifyDevdNetworkFailure,
  DEFAULT_DEVD_BASE_URL,
  DevdApiError,
  type DevdNetworkFailureKind,
} from "../devd/client.ts";
import {
  useCreateDevdLease,
  useDevdLanScan,
  useDevdScan,
} from "../devd/hooks.ts";
import type { DevdDevice } from "../devd/types.ts";
import type { StoredDevice } from "../devices/device-store.ts";
import {
  getDeviceControlQueryOptions,
  getDeviceStatusQueryOptions,
  upsertRealDevice,
  useAddDeviceMutation,
  useAddRealDeviceMutation,
  useDeviceIdentity,
  useDevicesQuery,
} from "../devices/hooks.ts";
import { syncDevicesQueryCache } from "../devices/query-cache.ts";
import { useDeviceStore } from "../devices/store-context.tsx";
import {
  getConnectionLabels,
  getDeviceRouteIntentFromHref,
} from "../layouts/console-navigation.ts";
import { readStoredDemoMode } from "../lib/demo-mode.ts";
import { isUnsupportedOperationError } from "../lib/http-error.ts";

type OverviewIntent = ReturnType<typeof getDeviceRouteIntentFromHref>;
type OverviewTranslator = ReturnType<typeof useTranslation>["t"];

type OverviewTopRightDetailParams = {
  t: OverviewTranslator;
  status: FastStatusView | undefined;
  statusError: HttpApiError | null;
  identityError: HttpApiError | null;
  identityLoading: boolean;
  linkValue: string;
  protectionValue: string;
  fallbackDetail: string;
};

function getOverviewIntent(searchStr: string): OverviewIntent {
  if (!searchStr) {
    return { route: "cc" };
  }

  const params = new URLSearchParams(searchStr);
  return getDeviceRouteIntentFromHref(params.get("returnTo"));
}

export function getOverviewTopRightDetail({
  t,
  status,
  statusError,
  identityError,
  identityLoading,
  linkValue,
  protectionValue,
  fallbackDetail,
}: OverviewTopRightDetailParams): string {
  if (status || statusError) {
    return `${linkValue} · ${protectionValue}`;
  }

  if (identityLoading) {
    return t("overview.checkingRequest");
  }

  if (identityError) {
    if (
      identityError.status === 0 &&
      (identityError.code ?? "NETWORK_ERROR") === "NETWORK_ERROR"
    ) {
      return t("overview.networkRetry");
    }
    return identityError.code ?? t("overview.offline");
  }

  return fallbackDetail;
}

type LanScanErrorOptions = {
  t: OverviewTranslator;
  devdUrl: string;
  devdBind: string;
  isDevdLoopbackPage: boolean;
  classifyNetworkFailure?: (
    baseUrl?: string,
  ) => Promise<DevdNetworkFailureKind>;
};

export async function resolveLanScanError(
  error: unknown,
  options: LanScanErrorOptions,
): Promise<string> {
  const { t, devdUrl, devdBind, isDevdLoopbackPage } = options;
  if (error instanceof DevdApiError) {
    if (error.code === "lan_scan_no_subnet") {
      return t("devices.scanNoSubnet");
    }
    if (error.code === "lan_scan_unavailable") {
      return t("devices.scanDevdInterfaceUnavailable");
    }
    if (error.code === "lan_scan_client_unavailable") {
      return t("devices.scanDevdClientUnavailable");
    }
    if (error.status === 404 || error.status === 405) {
      return t("devices.scanDevdUnsupported");
    }
    if (error.code === "NETWORK_ERROR") {
      const classify =
        options.classifyNetworkFailure ?? classifyDevdNetworkFailure;
      const kind = await classify(devdUrl);
      if (kind === "unsupported") {
        return t("devices.scanDevdUnsupported");
      }
      if (kind === "reachable") {
        return t("devices.scanFailed", { message: error.message });
      }
      if (kind === "cors_blocked") {
        return t("devices.scanDevdOriginBlocked", {
          url: devdUrl,
          bind: devdBind,
          message: error.message,
        });
      }
      return isDevdLoopbackPage
        ? t("devices.scanDevdUnavailable", {
            url: devdUrl,
            bind: devdBind,
            message: error.message,
          })
        : t("devices.scanDevdUnavailableOrBlocked", {
            url: devdUrl,
            bind: devdBind,
            message: error.message,
          });
    }
    return t("devices.scanFailed", { message: error.message });
  }
  return t("devices.scanFailed", {
    message:
      error instanceof Error ? error.message : t("dashboard.errors.unknown"),
  });
}

function isLikelyLanBaseUrl(baseUrl: string): boolean {
  try {
    const url = new URL(baseUrl);
    const hostname = url.hostname.toLowerCase();
    return (
      hostname !== "localhost" && hostname !== "127.0.0.1" && hostname !== "::1"
    );
  } catch {
    return false;
  }
}

async function readIdentityForBinding(
  baseUrl: string,
): Promise<Identity | undefined> {
  try {
    return await getIdentity(baseUrl);
  } catch {
    return undefined;
  }
}

export function resolveDevdBridgeBind(baseUrl: string): string {
  try {
    const url = new URL(baseUrl);
    const hostname = url.hostname === "localhost" ? "127.0.0.1" : url.hostname;
    const isIpv4 =
      /^\d{1,3}(\.\d{1,3}){3}$/.test(hostname) &&
      hostname.split(".").every((part) => Number(part) <= 255);
    const isIpv6 = /^\[[0-9a-f:]+\]$/i.test(hostname);
    if (!isIpv4 && !isIpv6) return "127.0.0.1:30180";
    const port = url.port || (url.protocol === "https:" ? "443" : "80");
    return `${hostname}:${port}`;
  } catch {
    return "127.0.0.1:30180";
  }
}

export function DevicesRoute() {
  const { t } = useTranslation();
  const deviceStore = useDeviceStore();
  const devicesQuery = useDevicesQuery();
  const addDeviceMutation = useAddDeviceMutation();
  const addRealDeviceMutation = useAddRealDeviceMutation();
  const isDemoMode =
    typeof window !== "undefined" &&
    readStoredDemoMode(window.localStorage) === true;
  const searchStr = useRouterState({
    select: (state) => state.location.searchStr,
  });
  const selectionMode = useMemo(
    () => new URLSearchParams(searchStr).has("returnTo"),
    [searchStr],
  );
  const selectionIntent = useMemo(
    () => getOverviewIntent(searchStr),
    [searchStr],
  );

  const [newDeviceName, setNewDeviceName] = useState("");
  const [newDeviceBaseUrl, setNewDeviceBaseUrl] = useState("");
  const [addDeviceError, setAddDeviceError] = useState<string | null>(null);

  const devices: StoredDevice[] = useMemo(
    () => devicesQuery.data ?? [],
    [devicesQuery.data],
  );
  const lastActiveDeviceId = deviceStore.getLastActiveDeviceId();

  const isMutating = addDeviceMutation.isPending;
  const isAddingReal = addRealDeviceMutation.isPending;

  const devdLanScan = useDevdLanScan();
  const [isScanPanelOpen, setIsScanPanelOpen] = useState(false);
  const [lanScanError, setLanScanError] = useState<string | null>(null);
  const lanScanAttempt = useRef(0);
  const lanScanAbortRef = useRef<AbortController | null>(null);
  const devdScan = useDevdScan();
  const createDevdLease = useCreateDevdLease();
  const [devdDevices, setDevdDevices] = useState<DevdDevice[]>([]);
  const [selectedDevdDeviceId, setSelectedDevdDeviceId] = useState("");
  const [devdError, setDevdError] = useState<string | null>(null);
  const devdBridgeBind = useMemo(
    () => resolveDevdBridgeBind(DEFAULT_DEVD_BASE_URL),
    [],
  );

  const lanScanDevices = devdLanScan.data?.devices ?? [];
  const lanScanSubnets = devdLanScan.data?.subnets ?? [];
  const lanScanCompleted = devdLanScan.isSuccess;

  useEffect(() => {
    return () => {
      lanScanAbortRef.current?.abort();
    };
  }, []);

  const startLanScan = () => {
    if (isDemoMode) return;
    const attempt = ++lanScanAttempt.current;
    lanScanAbortRef.current?.abort();
    const controller = new AbortController();
    lanScanAbortRef.current = controller;
    setLanScanError(null);
    devdLanScan.reset();
    devdLanScan.mutate(controller.signal, {
      onError: (error) => {
        if (controller.signal.aborted) return;
        setLanScanError(
          t("devices.scanFailed", {
            message:
              error instanceof Error
                ? error.message
                : t("dashboard.errors.unknown"),
          }),
        );
        void resolveLanScanError(error, {
          t,
          devdUrl: DEFAULT_DEVD_BASE_URL,
          devdBind: devdBridgeBind,
          isDevdLoopbackPage:
            typeof window !== "undefined" &&
            isDevdLoopbackPageOrigin(window.location.origin),
        })
          .then((message) => {
            if (lanScanAttempt.current === attempt) {
              setLanScanError(message);
            }
          })
          .catch(() => {});
      },
      onSettled: () => {
        if (lanScanAbortRef.current === controller) {
          lanScanAbortRef.current = null;
        }
      },
    });
  };

  const cancelLanScan = () => {
    if (!lanScanAbortRef.current) return;
    lanScanAttempt.current += 1;
    lanScanAbortRef.current.abort();
    lanScanAbortRef.current = null;
    setLanScanError(null);
    devdLanScan.reset();
  };

  const isScanning = devdLanScan.isPending;

  return (
    <PageContainer variant="workspace" className="space-y-8">
      <header className="space-y-3">
        <div className="flex flex-wrap items-start justify-between gap-4">
          <div>
            <h2 className="text-2xl font-bold">
              {selectionMode ? t("devices.selectionTitle") : t("devices.title")}
            </h2>
            <p className="mt-1 max-w-3xl text-sm text-base-content/70">
              {selectionMode
                ? t("devices.selectionSubtitle")
                : t("devices.subtitle")}
            </p>
          </div>
          <div className="rounded-2xl border border-base-300/70 bg-base-200/30 px-4 py-3 text-xs text-base-content/60">
            <div className="font-mono uppercase tracking-[0.14em] text-base-content/45">
              {selectionMode ? t("devices.selectedView") : t("devices.label")}
            </div>
            <div className="mt-2">
              {selectionMode
                ? `${selectionIntent.route.toUpperCase()}${selectionIntent.panel ? ` · ${t("devices.pdPanel")}` : ""}`
                : t("devices.deviceCount", { count: devices.length })}
            </div>
          </div>
        </div>
      </header>

      <section className="space-y-4">
        <div className="flex items-end justify-between gap-4">
          <div>
            <div className="text-xs font-mono uppercase tracking-[0.14em] text-base-content/45">
              {t("devices.deviceListLabel")}
            </div>
            <h3 className="mt-1 text-lg font-bold">
              {t("devices.knownDevices")}
            </h3>
          </div>
        </div>

        {devicesQuery.isLoading ? (
          <div className="ll-panel bg-base-100 shadow-sm border border-base-200">
            <div className="ll-panel-body p-8 text-center text-base-content/60">
              {t("devices.loading")}
            </div>
          </div>
        ) : devices.length === 0 ? (
          <div className="ll-panel bg-base-100 shadow-sm border border-base-200">
            <div className="ll-panel-body p-8 text-center space-y-4">
              <p className="text-base-content/80 text-lg">
                {t("devices.empty")}
              </p>
              <div className="border-t border-base-300/70 pt-4">
                <p className="text-sm text-base-content/70">
                  {t("devices.sampleHint")}
                </p>
                <button
                  type="button"
                  className="ll-button ll-button-secondary ll-button-sm mt-4"
                  onClick={() => {
                    addDeviceMutation.mutate(undefined);
                  }}
                  disabled={isMutating}
                >
                  {isMutating
                    ? t("devices.addingSample")
                    : t("devices.addSample")}
                </button>
              </div>
            </div>
          </div>
        ) : (
          <div className="grid gap-4 xl:grid-cols-2">
            {devices.map((device) => (
              <OverviewDeviceCard
                key={device.id}
                device={device}
                isCurrentDevice={device.id === lastActiveDeviceId}
                selectionMode={selectionMode}
                selectionIntent={selectionIntent}
              />
            ))}
          </div>
        )}
      </section>

      <section className="space-y-5">
        <div className="flex flex-wrap items-end justify-between gap-4">
          <div>
            <div className="text-xs font-mono uppercase tracking-[0.14em] text-base-content/45">
              {t("devices.toolsLabel")}
            </div>
            <h3 className="mt-1 text-lg font-bold">
              {t("devices.toolsTitle")}
            </h3>
          </div>
          {ENABLE_MOCK_DEVTOOLS ? (
            <div className="flex items-center gap-3">
              <button
                type="button"
                onClick={() => {
                  addDeviceMutation.mutate(undefined);
                }}
                disabled={isMutating}
                className="ll-button ll-button-secondary ll-button-sm"
              >
                {isMutating
                  ? t("devices.addingDevice")
                  : t("devices.addSample")}
              </button>
            </div>
          ) : null}
        </div>

        <div className="grid gap-6 xl:grid-cols-[1.2fr_1fr]">
          <div className="space-y-6">
            <div className="ll-panel bg-base-100 shadow-sm border border-base-200">
              <div className="ll-panel-body p-4">
                <form
                  onSubmit={(event) => {
                    event.preventDefault();

                    if (isDemoMode) {
                      setAddDeviceError(t("devices.demoAddBlocked"));
                      return;
                    }

                    const name = newDeviceName.trim();
                    const baseUrl = newDeviceBaseUrl.trim();

                    if (!name || !baseUrl) {
                      setAddDeviceError(t("devices.nameRequired"));
                      return;
                    }

                    const lowerBaseUrl = baseUrl.toLowerCase();
                    if (
                      !lowerBaseUrl.startsWith("http://") &&
                      !lowerBaseUrl.startsWith("https://")
                    ) {
                      setAddDeviceError(t("devices.baseUrlProtocolRequired"));
                      return;
                    }

                    setAddDeviceError(null);
                    void (async () => {
                      const identity = await readIdentityForBinding(baseUrl);
                      addRealDeviceMutation.mutate(
                        {
                          name,
                          baseUrl,
                          identityDeviceId: identity?.device_id,
                          connectionMarks: isLikelyLanBaseUrl(baseUrl)
                            ? ["lan"]
                            : undefined,
                          identity,
                        },
                        {
                          onSuccess: () => {
                            setNewDeviceName("");
                            setNewDeviceBaseUrl("");
                          },
                        },
                      );
                    })();
                  }}
                  className="flex flex-col gap-4"
                >
                  <div>
                    <h4 className="ll-panel-title text-base">
                      {t("devices.registerTitle")}
                    </h4>
                    <p className="mt-1 text-xs text-base-content/60">
                      {t("devices.registerHint")}
                    </p>
                  </div>

                  {isDemoMode ? (
                    <output className="ll-alert ll-alert-info text-sm">
                      {t("devices.demoActive")}
                    </output>
                  ) : null}

                  <div className="flex flex-wrap gap-4 items-end">
                    <label className="ll-form-control flex-1 min-w-[200px]">
                      <div className="ll-label-row pb-1">
                        <span className="ll-label-text">
                          {t("devices.nameLabel")}
                        </span>
                      </div>
                      <input
                        id="device-name"
                        name="device_name"
                        type="text"
                        value={newDeviceName}
                        onChange={(event) =>
                          setNewDeviceName(event.target.value)
                        }
                        placeholder="My LoadLynx"
                        disabled={isDemoMode}
                        className="ll-input w-full"
                      />
                    </label>
                    <label className="ll-form-control flex-[2] min-w-[250px]">
                      <div className="ll-label-row pb-1">
                        <span className="ll-label-text">
                          {t("devices.baseUrlLabel")}
                        </span>
                      </div>
                      <input
                        id="device-base-url"
                        name="device_base_url"
                        type="text"
                        value={newDeviceBaseUrl}
                        onChange={(event) =>
                          setNewDeviceBaseUrl(event.target.value)
                        }
                        placeholder="http://loadlynx-a1b2c3.local"
                        disabled={isDemoMode}
                        className="ll-input w-full"
                      />
                    </label>
                    <button
                      type="submit"
                      disabled={isAddingReal || isDemoMode}
                      className="ll-button ll-button-primary"
                    >
                      {isAddingReal
                        ? t("devices.adding")
                        : t("devices.addDevice")}
                    </button>
                  </div>

                  {addDeviceError ? (
                    <div
                      role="alert"
                      className="ll-alert ll-alert-error text-sm py-2"
                    >
                      <span>{addDeviceError}</span>
                    </div>
                  ) : (
                    <div className="text-xs text-base-content/60">
                      {t("devices.hostnameHint")}{" "}
                      <code className="code">http://loadlynx-d68638.local</code>
                    </div>
                  )}
                </form>
              </div>
            </div>

            <div className="ll-panel bg-base-100 shadow-sm border border-base-200">
              <div className="ll-panel-body p-4 gap-4">
                <div className="flex flex-col gap-1 sm:flex-row sm:items-center sm:justify-between">
                  <div>
                    <h4 className="ll-panel-title text-base">
                      {t("devices.localDevd")}
                    </h4>
                    <p className="text-xs text-base-content/60">
                      {t("devices.localDevdHint")}{" "}
                      <code className="code">{DEFAULT_DEVD_BASE_URL}</code>.
                    </p>
                  </div>
                  <button
                    type="button"
                    className="ll-button ll-button-sm ll-button-outline"
                    disabled={isDemoMode || devdScan.isPending}
                    onClick={() => {
                      if (isDemoMode) return;
                      setDevdError(null);
                      devdScan.mutate(undefined, {
                        onSuccess: (payload) => {
                          setDevdDevices(payload.devices);
                          setSelectedDevdDeviceId(payload.devices[0]?.id ?? "");
                        },
                        onError: (error) => {
                          setDevdError(
                            error instanceof Error
                              ? error.message
                              : t("devices.devdScanFailed"),
                          );
                        },
                      });
                    }}
                  >
                    {t("devices.refresh")}
                  </button>
                </div>

                {devdError ? (
                  <div
                    role="alert"
                    className="ll-alert ll-alert-error py-2 text-sm"
                  >
                    <span>{devdError}</span>
                  </div>
                ) : null}

                {devdDevices.length > 0 ? (
                  <>
                    <div className="grid gap-3 lg:grid-cols-[minmax(0,1fr)_auto] lg:items-end">
                      <label className="ll-form-control">
                        <div className="ll-label-row pb-1">
                          <span className="ll-label-text">
                            {t("devices.availableDevice")}
                          </span>
                        </div>
                        <select
                          id="devd-candidate"
                          name="devd_candidate"
                          className="ll-select ll-select-sm w-full"
                          value={selectedDevdDeviceId}
                          onChange={(event) =>
                            setSelectedDevdDeviceId(event.target.value)
                          }
                        >
                          {devdDevices.map((device) => (
                            <option key={device.id} value={device.id}>
                              {device.display_name} · {device.id}
                            </option>
                          ))}
                        </select>
                      </label>
                      <button
                        type="button"
                        className="ll-button ll-button-primary ll-button-sm"
                        disabled={
                          isDemoMode ||
                          !selectedDevdDeviceId ||
                          createDevdLease.isPending
                        }
                        onClick={() => {
                          if (isDemoMode) return;
                          const candidate = devdDevices.find(
                            (device) => device.id === selectedDevdDeviceId,
                          );
                          if (!candidate) return;
                          createDevdLease.mutate(candidate.id, {
                            onSuccess: (lease) => {
                              const devd = {
                                baseUrl: DEFAULT_DEVD_BASE_URL,
                                deviceId: candidate.id,
                                leaseId: lease.lease_id,
                              };
                              const baseUrl = buildDevdCompatBaseUrl(devd);
                              void (async () => {
                                const [identityResult, wifiResult] =
                                  await Promise.allSettled([
                                    getIdentity(baseUrl),
                                    getWifiStatus(baseUrl),
                                  ]);
                                const identity =
                                  identityResult.status === "fulfilled"
                                    ? identityResult.value
                                    : candidate.identity;
                                const wifi =
                                  wifiResult.status === "fulfilled"
                                    ? wifiResult.value
                                    : undefined;
                                addRealDeviceMutation.mutate({
                                  name: candidate.display_name,
                                  baseUrl,
                                  identityDeviceId:
                                    lease.identity_device_id ??
                                    identity?.device_id ??
                                    undefined,
                                  connectionMarks: ["usb"],
                                  lan: candidate.lan_endpoint
                                    ? { baseUrl: candidate.lan_endpoint }
                                    : undefined,
                                  devd,
                                  identity,
                                  wifi,
                                });
                              })();
                            },
                            onError: (error) => {
                              setDevdError(
                                error instanceof Error
                                  ? error.message
                                  : t("devices.createLeaseFailed"),
                              );
                            },
                          });
                        }}
                      >
                        {t("devices.addFromDevd")}
                      </button>
                    </div>

                    <div className="overflow-x-auto">
                      <table className="ll-table ll-table-xs">
                        <thead>
                          <tr>
                            <th>{t("devices.candidate")}</th>
                            <th>{t("devices.digital")}</th>
                            <th>{t("devices.analog")}</th>
                            <th>{t("devices.lan")}</th>
                            <th>{t("devices.state")}</th>
                          </tr>
                        </thead>
                        <tbody>
                          {devdDevices.map((device) => (
                            <tr key={device.id}>
                              <td>
                                <div className="font-medium">
                                  {device.display_name}
                                </div>
                                <div className="font-mono text-[11px] opacity-60">
                                  {device.id}
                                </div>
                              </td>
                              <td className="font-mono text-[11px]">
                                {device.digital_target?.port_path ?? "-"}
                              </td>
                              <td className="font-mono text-[11px]">
                                {device.analog_target?.probe_selector ?? "-"}
                              </td>
                              <td className="font-mono text-[11px]">
                                {device.lan_endpoint ?? "-"}
                              </td>
                              <td>{device.connection}</td>
                            </tr>
                          ))}
                        </tbody>
                      </table>
                    </div>
                  </>
                ) : (
                  <div className="text-xs text-base-content/60">
                    {t("devices.noDevdDevices")}
                  </div>
                )}
              </div>
            </div>
          </div>

          <div className="space-y-6">
            <div className="ll-panel bg-base-100 shadow-sm border border-base-200">
              <div className="ll-panel-body p-4">
                <div className="flex justify-between items-center">
                  <div>
                    <h4 className="ll-panel-title text-base">
                      {t("devices.lanScan")}
                    </h4>
                    <p className="mt-1 text-xs text-base-content/60">
                      {t("devices.lanScanHint")}
                    </p>
                  </div>
                  <button
                    type="button"
                    onClick={() => {
                      if (isDemoMode) return;
                      setIsScanPanelOpen(!isScanPanelOpen);
                    }}
                    disabled={isDemoMode}
                    className="ll-button ll-button-sm ll-button-ghost"
                  >
                    {isScanPanelOpen
                      ? t("devices.hideScan")
                      : isScanning
                        ? t("devices.scanning")
                        : t("devices.scanNetwork")}
                  </button>
                </div>

                {isScanPanelOpen ? (
                  <div className="mt-4 space-y-4">
                    <div className="ll-alert ll-alert-warning text-xs">
                      <span>{t("devices.scanWarning")}</span>
                    </div>

                    <div className="flex flex-wrap items-center gap-3">
                      <button
                        type="button"
                        onClick={startLanScan}
                        disabled={isDemoMode || isScanning}
                        className="ll-button ll-button-primary ll-button-sm shrink-0"
                      >
                        {isScanning
                          ? t("devices.scanning")
                          : t("devices.startScan")}
                      </button>
                      {isScanning ? (
                        <button
                          type="button"
                          className="ll-button ll-button-ghost ll-button-sm"
                          onClick={cancelLanScan}
                        >
                          {t("devices.cancel")}
                        </button>
                      ) : null}
                      {lanScanSubnets.length > 0 ? (
                        <div className="text-xs text-base-content/65">
                          {t("devices.scannedSubnets", {
                            subnets: lanScanSubnets.join(", "),
                          })}
                        </div>
                      ) : null}
                    </div>

                    {lanScanError ? (
                      <div className="text-error text-sm">{lanScanError}</div>
                    ) : null}

                    {lanScanDevices.length > 0 ? (
                      <div>
                        <h5 className="font-bold text-sm mb-2">
                          {t("devices.discoveredDevices", {
                            count: lanScanDevices.length,
                          })}
                        </h5>
                        <div className="overflow-x-auto">
                          <table className="ll-table ll-table-xs">
                            <thead>
                              <tr>
                                <th>{t("devices.hostname")}</th>
                                <th>{t("devices.ip")}</th>
                                <th>{t("devices.deviceId")}</th>
                                <th>{t("devices.action")}</th>
                              </tr>
                            </thead>
                            <tbody>
                              {lanScanDevices.map((d) => (
                                <tr key={d.ip}>
                                  <td>{d.hostname || "-"}</td>
                                  <td className="font-mono">{d.ip}</td>
                                  <td className="font-mono">
                                    {d.identity.device_id}
                                  </td>
                                  <td>
                                    <button
                                      type="button"
                                      className="ll-button ll-button-xs ll-button-outline ll-button-primary"
                                      onClick={() => {
                                        addRealDeviceMutation.mutate({
                                          name:
                                            d.hostname ||
                                            d.identity.device_id ||
                                            `Device ${d.ip}`,
                                          baseUrl:
                                            d.base_url || `http://${d.ip}`,
                                          identityDeviceId:
                                            d.identity.device_id,
                                          connectionMarks: ["lan"],
                                          identity: d.identity,
                                        });
                                      }}
                                      disabled={isAddingReal}
                                    >
                                      {t("devices.add")}
                                    </button>
                                  </td>
                                </tr>
                              ))}
                            </tbody>
                          </table>
                        </div>
                      </div>
                    ) : null}

                    {lanScanCompleted && lanScanDevices.length === 0 ? (
                      <div className="text-sm text-base-content/60 italic">
                        {t("overview.managementEmpty")}
                      </div>
                    ) : null}
                  </div>
                ) : null}
              </div>
            </div>
          </div>
        </div>
      </section>
    </PageContainer>
  );
}

function OverviewDeviceCard(props: {
  device: StoredDevice;
  isCurrentDevice: boolean;
  selectionMode: boolean;
  selectionIntent: OverviewIntent;
}) {
  const { t } = useTranslation();
  const { device, isCurrentDevice, selectionMode, selectionIntent } = props;
  const store = useDeviceStore();
  const queryClient = useQueryClient();
  const identityQuery = useDeviceIdentity(device);
  const statusQuery = useQuery<FastStatusView, HttpApiError>({
    ...getDeviceStatusQueryOptions({
      deviceId: device.id,
      baseUrl: device.baseUrl,
      enabled: Boolean(device.baseUrl),
      refetchInterval: false,
      retry: 1,
      retryDelay: 250,
    }),
  });
  const controlQuery = useQuery<ControlView, HttpApiError>({
    ...getDeviceControlQueryOptions({
      deviceId: device.id,
      baseUrl: device.baseUrl,
      enabled: Boolean(device.baseUrl),
      retryDelay: 250,
    }),
    retry: 1,
  });
  const identity = identityQuery.data;
  const status = statusQuery.data;
  const control = controlQuery.data;
  const connectionLabels = getConnectionLabels(device);

  useEffect(() => {
    const identityDeviceId = identity?.device_id?.trim();
    if (!identityDeviceId) {
      return;
    }

    const current = store.getDevices();
    const next = upsertRealDevice(current, {
      name: device.name,
      baseUrl: device.baseUrl,
      identityDeviceId,
      connectionMarks: device.connectionMarks,
      lan: device.lan,
      devd: device.devd,
      webSerial: device.webSerial,
      identity,
    });
    if (JSON.stringify(current) === JSON.stringify(next)) {
      return;
    }

    store.setDevices(next);
    syncDevicesQueryCache(queryClient, store.getDevices());
  }, [device, identity, queryClient, store]);

  let statusTone = "ok" as "ok" | "warn" | "danger";
  let statusLabel = t("overview.online");
  let statusDetail = identity?.network.ip ?? t("overview.noLiveIdentity");
  const dashboardLabel = selectionMode
    ? t("overview.selectionAction")
    : t("overview.dashboardAction");
  const modeLabel = getOverviewModeLabel(control, status);
  const identitySummary = identity
    ? [
        identity.short_id ? `#${identity.short_id}` : null,
        identity.network.ip,
        `API ${identity.capabilities.api_version}`,
      ]
        .filter(Boolean)
        .join(" · ")
    : t("overview.noLiveIdentity");
  const identityDetail = identity
    ? `${identity.hostname ?? identity.network.hostname}`
    : statusDetail;
  const voltageSummary = getOverviewVoltageSummary(t, status);
  const currentSummary = getOverviewCurrentSummary(t, status);
  const powerSummary = getOverviewPowerSummary(t, status);
  const resistanceSummary = getOverviewResistanceSummary(t, status);
  const modeSummary = getOverviewModeSummary(t, control, modeLabel);
  const linkSummary = getOverviewLinkSummary(t, status, statusQuery.error);
  const protectionSummary = getOverviewProtectionSummary(t, status, control);

  if (identityQuery.isLoading || identityQuery.isFetching) {
    statusTone = "warn";
    statusLabel = t("overview.checking");
    statusDetail = t("overview.checkingRequest");
  } else if (
    status?.fault_flags_decoded.length ||
    status?.analog_state === "faulted"
  ) {
    statusTone = "danger";
    statusLabel = t("overview.protectionFault");
    statusDetail =
      status.fault_flags_decoded.length > 0
        ? formatOverviewToken(status.fault_flags_decoded[0])
        : formatOverviewToken(status.analog_state);
  } else if (
    status?.analog_state === "cal_missing" ||
    control?.uv_latched ||
    status?.link_up === false
  ) {
    statusTone = "warn";
    statusLabel =
      status?.link_up === false
        ? t("overview.linkDown")
        : t("overview.statusAttention");
    statusDetail = control?.uv_latched
      ? t("overview.protectionUvLatch")
      : status?.analog_state === "cal_missing"
        ? t("overview.protectionCalMissing")
        : statusDetail;
  } else if (identityQuery.isError) {
    statusTone = "danger";
    statusLabel = t("overview.offline");
    if (isHttpApiError(identityQuery.error)) {
      const code = identityQuery.error.code ?? "HTTP_ERROR";
      statusDetail =
        identityQuery.error.status === 0 && code === "NETWORK_ERROR"
          ? t("overview.networkRetry")
          : `${code}: ${identityQuery.error.message}`;
      if (isUnsupportedOperationError(identityQuery.error)) {
        statusTone = "warn";
        statusLabel = t("overview.httpPartial");
      }
    }
  }
  const topRightDetail = getOverviewTopRightDetail({
    t,
    status,
    statusError: statusQuery.error,
    identityError: identityQuery.error,
    identityLoading: identityQuery.isLoading || identityQuery.isFetching,
    linkValue: linkSummary.value,
    protectionValue: protectionSummary.value,
    fallbackDetail: statusDetail,
  });

  return (
    <article
      className={`ll-panel bg-base-100 shadow-sm border border-base-200 ${isCurrentDevice ? "ring-1 ring-cyan-400/35" : ""}`}
    >
      <div className="ll-panel-body p-5">
        <div className="flex items-start justify-between gap-4">
          <div className="min-w-0">
            <h4 className="truncate text-lg font-bold">{device.name}</h4>
            <p className="mt-1 font-mono text-xs text-base-content/55">
              {device.id}
            </p>
            <div className="mt-3 flex flex-wrap gap-2">
              {connectionLabels.map((label) => (
                <span
                  key={label}
                  className="rounded-full border border-base-300/75 bg-base-200/35 px-2.5 py-1 text-[10px] font-mono uppercase tracking-[0.12em] text-base-content/70"
                >
                  {label}
                </span>
              ))}
            </div>
          </div>
          <div className="flex min-w-[9rem] flex-col items-end gap-2 text-right">
            <div className="flex flex-wrap justify-end gap-2">
              {isCurrentDevice ? (
                <StatusPill tone="ok" label={t("overview.currentDevice")} />
              ) : null}
              <StatusPill tone={statusTone} label={statusLabel} />
            </div>
            <div className="max-w-full text-[11px] text-base-content/55">
              {topRightDetail}
            </div>
          </div>
        </div>

        <div className="grid gap-x-5 gap-y-4 border-y border-base-300/65 py-5 sm:grid-cols-2 xl:grid-cols-5">
          <OverviewStat
            label={t("overview.voltage")}
            value={voltageSummary.value}
            detail={voltageSummary.detail}
            tone={voltageSummary.tone}
            emphasize
          />
          <OverviewStat
            label={t("overview.current")}
            value={currentSummary.value}
            detail={currentSummary.detail}
            tone={currentSummary.tone}
            emphasize
          />
          <OverviewStat
            label={t("overview.power")}
            value={powerSummary.value}
            detail={powerSummary.detail}
            tone={powerSummary.tone}
            emphasize
          />
          <OverviewStat
            label={t("overview.resistance")}
            value={resistanceSummary.value}
            detail={resistanceSummary.detail}
            tone={resistanceSummary.tone}
            emphasize
          />
          <OverviewStat
            label={t("overview.mode")}
            value={modeSummary.value}
            detail={modeSummary.detail}
            tone={modeSummary.tone}
            emphasize
          />
        </div>

        <div className="flex flex-wrap items-end justify-between gap-4 pt-1">
          <div className="min-w-0 flex-1 text-xs text-base-content/60">
            <div className="truncate text-sm font-semibold text-base-content/85">
              {identitySummary}
            </div>
            <div className="mt-1 truncate">{identityDetail}</div>
          </div>

          <div className="flex flex-wrap justify-end gap-3">
            <PrimaryDeviceLink
              deviceId={device.id}
              selectionMode={selectionMode}
              selectionIntent={selectionIntent}
              label={dashboardLabel}
            />
            {!selectionMode ? (
              <Link
                to="/$deviceId/settings"
                params={{ deviceId: device.id }}
                className="ll-button ll-button-sm ll-button-outline"
              >
                {t("overview.systemAction")}
              </Link>
            ) : null}
          </div>
        </div>
      </div>
    </article>
  );
}

function OverviewStat(props: {
  label: string;
  value: string;
  detail: string | null;
  tone: "ok" | "warn" | "danger" | "neutral";
  emphasize?: boolean;
}) {
  const valueClass =
    props.tone === "danger"
      ? "text-red-100"
      : props.tone === "warn"
        ? "text-amber-100"
        : props.tone === "ok"
          ? "text-cyan-100"
          : "text-base-content/90";

  const valueSizeClass = props.emphasize
    ? "text-[1.45rem] leading-none sm:text-[1.7rem]"
    : "text-sm";

  return (
    <div className="min-w-0">
      <div className="text-[10px] font-mono uppercase tracking-[0.14em] text-base-content/45">
        {props.label}
      </div>
      <div className={`mt-2 font-semibold ${valueSizeClass} ${valueClass}`}>
        {props.value}
      </div>
      {props.detail ? (
        <div className="mt-1 truncate text-xs text-base-content/58">
          {props.detail}
        </div>
      ) : null}
    </div>
  );
}

function PrimaryDeviceLink(props: {
  deviceId: string;
  selectionMode: boolean;
  selectionIntent: OverviewIntent;
  label: string;
}) {
  const { deviceId, selectionMode, selectionIntent, label } = props;

  if (!selectionMode) {
    return (
      <Link
        to="/$deviceId/cc"
        params={{ deviceId }}
        className="ll-button ll-button-primary ll-button-sm"
      >
        {label}
      </Link>
    );
  }

  if (selectionIntent.route === "settings") {
    return (
      <Link
        to="/$deviceId/settings"
        params={{ deviceId }}
        className="ll-button ll-button-primary ll-button-sm"
      >
        {label}
      </Link>
    );
  }

  if (selectionIntent.route === "status") {
    return (
      <Link
        to="/$deviceId/status"
        params={{ deviceId }}
        className="ll-button ll-button-primary ll-button-sm"
      >
        {label}
      </Link>
    );
  }

  if (selectionIntent.route === "calibration") {
    return (
      <Link
        to="/$deviceId/calibration"
        params={{ deviceId }}
        className="ll-button ll-button-primary ll-button-sm"
      >
        {label}
      </Link>
    );
  }

  if (selectionIntent.route === "firmware") {
    return (
      <Link
        to="/$deviceId/firmware"
        params={{ deviceId }}
        className="ll-button ll-button-primary ll-button-sm"
      >
        {label}
      </Link>
    );
  }

  if (selectionIntent.route === "about") {
    return (
      <Link
        to="/$deviceId/about"
        params={{ deviceId }}
        className="ll-button ll-button-primary ll-button-sm"
      >
        {label}
      </Link>
    );
  }

  return (
    <Link
      to="/$deviceId/cc"
      params={{ deviceId }}
      search={selectionIntent.panel ? { panel: "pd" } : undefined}
      className="ll-button ll-button-primary ll-button-sm"
    >
      {label}
    </Link>
  );
}

function StatusPill(props: { tone: "ok" | "warn" | "danger"; label: string }) {
  const className =
    props.tone === "danger"
      ? "border-red-300/35 bg-red-400/12 text-red-100"
      : props.tone === "warn"
        ? "border-amber-300/35 bg-amber-400/12 text-amber-100"
        : "border-emerald-300/35 bg-emerald-400/12 text-emerald-100";

  return (
    <span
      className={`inline-flex items-center rounded-full border px-3 py-1 text-[10px] font-mono uppercase tracking-[0.14em] ${className}`}
    >
      {props.label}
    </span>
  );
}

function getOverviewModeLabel(
  control: ControlView | undefined,
  status: FastStatusView | undefined,
): "CC" | "CV" | "CP" | "CR" | null {
  const controlMode = control?.preset.mode;
  if (controlMode === "cc") return "CC";
  if (controlMode === "cv") return "CV";
  if (controlMode === "cp") return "CP";
  if (controlMode === "cr") return "CR";

  if (!status) return null;
  if (status.raw.mode === 2) return "CV";
  if (status.raw.mode === 3) return "CP";
  return "CC";
}

function getOverviewVoltageSummary(
  t: ReturnType<typeof useTranslation>["t"],
  status: FastStatusView | undefined,
) {
  if (!status) {
    return {
      value: t("overview.readingUnavailable"),
      detail: t("overview.readingPending"),
      tone: "neutral" as const,
    };
  }

  const voltageV = status.raw.v_remote_mv / 1_000;
  return {
    value: `${voltageV.toFixed(3)} V`,
    detail: null,
    tone: "ok" as const,
  };
}

function getOverviewCurrentSummary(
  t: ReturnType<typeof useTranslation>["t"],
  status: FastStatusView | undefined,
) {
  if (!status) {
    return {
      value: t("overview.readingUnavailable"),
      detail: t("overview.readingPending"),
      tone: "neutral" as const,
    };
  }

  const totalCurrentA =
    (status.raw.i_local_ma + status.raw.i_remote_ma) / 1_000;

  return {
    value: `${totalCurrentA.toFixed(3)} A`,
    detail: null,
    tone: "ok" as const,
  };
}

function getOverviewPowerSummary(
  t: ReturnType<typeof useTranslation>["t"],
  status: FastStatusView | undefined,
) {
  if (!status) {
    return {
      value: t("overview.readingUnavailable"),
      detail: t("overview.readingPending"),
      tone: "neutral" as const,
    };
  }

  const powerW = status.raw.calc_p_mw / 1_000;

  return {
    value: `${powerW.toFixed(2)} W`,
    detail: null,
    tone: "ok" as const,
  };
}

function getOverviewResistanceSummary(
  t: ReturnType<typeof useTranslation>["t"],
  status: FastStatusView | undefined,
) {
  if (!status) {
    return {
      value: t("overview.readingUnavailable"),
      detail: t("overview.readingPending"),
      tone: "neutral" as const,
    };
  }

  const totalCurrentMa = status.raw.i_local_ma + status.raw.i_remote_ma;
  if (totalCurrentMa <= 0) {
    return {
      value: t("overview.readingUnavailable"),
      detail: null,
      tone: "neutral" as const,
    };
  }

  const resistanceOhms = status.raw.v_remote_mv / totalCurrentMa;

  return {
    value: `${resistanceOhms.toFixed(2)} Ω`,
    detail: null,
    tone: "ok" as const,
  };
}

function getOverviewModeSummary(
  t: ReturnType<typeof useTranslation>["t"],
  control: ControlView | undefined,
  modeLabel: "CC" | "CV" | "CP" | "CR" | null,
) {
  if (!control && !modeLabel) {
    return {
      value: t("overview.readingUnavailable"),
      detail: t("overview.modePending"),
      tone: "neutral" as const,
    };
  }

  if (!modeLabel) {
    return {
      value: control?.output_enabled
        ? t("overview.readingUnavailable")
        : t("overview.modeOff"),
      detail: control?.output_enabled ? t("overview.modePending") : null,
      tone: control?.output_enabled ? ("neutral" as const) : ("warn" as const),
    };
  }

  return {
    value: modeLabel,
    detail: control?.output_enabled
      ? t("overview.outputOn")
      : t("overview.outputOff"),
    tone: control?.output_enabled ? ("ok" as const) : ("warn" as const),
  };
}

function getOverviewLinkSummary(
  t: ReturnType<typeof useTranslation>["t"],
  status: FastStatusView | undefined,
  error: HttpApiError | null,
) {
  if (status) {
    return {
      value: status.link_up ? t("overview.linkUp") : t("overview.linkDown"),
      detail: formatOverviewToken(status.analog_state),
      tone: status.link_up ? ("ok" as const) : ("warn" as const),
    };
  }

  if (error) {
    return {
      value: t("overview.offline"),
      detail: error.code ?? "HTTP_ERROR",
      tone: "danger" as const,
    };
  }

  return {
    value: t("overview.checking"),
    detail: t("overview.checkingRequest"),
    tone: "neutral" as const,
  };
}

function getOverviewProtectionSummary(
  t: ReturnType<typeof useTranslation>["t"],
  status: FastStatusView | undefined,
  control: ControlView | undefined,
) {
  if (!status) {
    return {
      value: t("overview.protectionPending"),
      detail: t("overview.modePending"),
      tone: "neutral" as const,
    };
  }

  const firstFault = status.fault_flags_decoded[0];
  if (firstFault || status.analog_state === "faulted") {
    return {
      value: t("overview.protectionFault"),
      detail: formatOverviewToken(firstFault ?? status.analog_state),
      tone: "danger" as const,
    };
  }
  if (control?.uv_latched) {
    return {
      value: t("overview.protectionUvLatch"),
      detail: t("overview.outputOff"),
      tone: "warn" as const,
    };
  }
  if (status.analog_state === "cal_missing") {
    return {
      value: t("overview.protectionCalMissing"),
      detail: formatOverviewToken(status.analog_state),
      tone: "warn" as const,
    };
  }
  if (!status.link_up) {
    return {
      value: t("overview.protectionLinkDown"),
      detail: formatOverviewToken(status.analog_state),
      tone: "warn" as const,
    };
  }

  return {
    value: t("overview.protectionOk"),
    detail:
      status.state_flags_decoded.length > 0
        ? formatOverviewToken(status.state_flags_decoded[0])
        : t("overview.online"),
    tone: "ok" as const,
  };
}

function formatOverviewToken(token: string): string {
  return token.replaceAll("_", " ");
}

export default DevicesRoute;
