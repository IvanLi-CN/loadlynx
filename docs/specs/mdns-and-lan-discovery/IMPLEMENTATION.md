# Implementation

## Status

- Current status: 已完成
- Last updated: 2027-01-01
- Origin: migrated from legacy planning docs.

## Implementation Summary

This canonical companion document was initialized from the legacy plan migration. Detailed implementation evidence remains in the migrated spec body and any referenced PR/HIL notes.

- 2027-01-01 LAN 扫描改由本机 `loadlynx-devd` 执行：枚举本机私网 IPv4 接口并并发探测各 `/24`，Web 通过 `POST /api/v1/lan/scan` 获取结果，移除种子 IP 输入；CLI `discover --lan-scan` 接入同一端点。
- 2027-01-01 Web 客户端：`web/src/devd/client.ts` 的 `scanDevdLanDevices` 调用 `POST /api/v1/lan/scan`，`web/src/devd/hooks.ts` 的 `useDevdLanScan` 管理请求状态，`web/src/routes/devices.tsx` 的 `DevicesRoute` 触发扫描并展示结果；浏览器网络失败由客户端合成 `NETWORK_ERROR`。
- 2026-08-05 Web `/24` 扫描改为仅从当前页面的私网 IPv4 派生；不再接受任意用户 seed，非私网主机上明确禁用扫描。

## Milestones

No explicit milestones were recorded in the legacy plan.

## Remaining Gaps

## Specification Companion Notes

`SPEC.md` owns the long-lived topic contract. Implementation progress, rollout records, documentation maintenance notes, and prior catalog state live in this companion document.

### Catalog Context
- Prior catalog status: 已完成
- Prior catalog timestamp: 2025-12-11
- Prior catalog origin: legacy planning taxonomy import.

### SPEC Metadata Context
- Lifecycle: active
- Status: 已完成
- Last: 2025-12-11

### 状态

- Status: 已完成
- Created: 2025-12-11
- Last: 2025-12-11
- Source: migrated from `mdns-and-lan-discovery.md` (removed)
