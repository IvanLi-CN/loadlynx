export type TargetAddressSpace = "local" | "loopback";

export type LocalNetworkRequestInit = RequestInit & {
  targetAddressSpace?: TargetAddressSpace;
};

function isPrivateIpv4(hostname: string): boolean {
  const parts = hostname.split(".").map(Number);
  if (
    parts.length !== 4 ||
    parts.some((part) => !Number.isInteger(part) || part < 0 || part > 255)
  ) {
    return false;
  }
  const [a, b] = parts;
  return (
    a === 10 ||
    (a === 172 && b >= 16 && b <= 31) ||
    (a === 192 && b === 168) ||
    (a === 169 && b === 254)
  );
}

export function targetAddressSpaceForHostname(
  hostname: string,
): TargetAddressSpace | undefined {
  const host = hostname
    .trim()
    .toLowerCase()
    .replace(/^\[|\]$/g, "");
  if (!host) {
    return undefined;
  }
  if (
    host === "localhost" ||
    host.endsWith(".localhost") ||
    host.startsWith("127.") ||
    host === "::1"
  ) {
    return "loopback";
  }
  if (isPrivateIpv4(host) || host.endsWith(".local")) {
    return "local";
  }
  if (host.includes(":")) {
    if (
      host.startsWith("fc") ||
      host.startsWith("fd") ||
      host.startsWith("fe8") ||
      host.startsWith("fe9") ||
      host.startsWith("fea") ||
      host.startsWith("feb")
    ) {
      return "local";
    }
  }
  return undefined;
}

export function targetAddressSpaceForUrl(
  url: string | URL,
): TargetAddressSpace | undefined {
  try {
    const parsed = typeof url === "string" ? new URL(url) : url;
    return targetAddressSpaceForHostname(parsed.hostname);
  } catch {
    return undefined;
  }
}

/**
 * Declares the target address space on a browser request so HTTPS pages can
 * reach HTTP LAN/loopback endpoints after the Local Network Access grant.
 * Browsers without targetAddressSpace support ignore the extra option.
 */
export function withTargetAddressSpace(
  url: string | URL,
  init?: RequestInit,
): RequestInit {
  const targetAddressSpace = targetAddressSpaceForUrl(url);
  if (!targetAddressSpace) {
    return init ?? {};
  }
  return {
    ...init,
    targetAddressSpace,
  } as LocalNetworkRequestInit;
}
