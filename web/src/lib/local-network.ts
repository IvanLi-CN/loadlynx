type TargetAddressSpace = "local" | "loopback";

type LocalNetworkRequestInit = RequestInit & {
  targetAddressSpace?: TargetAddressSpace;
};

function parseIpv4(hostname: string): [number, number, number, number] | null {
  const parts = hostname.split(".");
  if (parts.length !== 4) {
    return null;
  }
  const octets = parts.map((part) =>
    /^\d{1,3}$/.test(part) ? Number(part) : Number.NaN,
  );
  if (
    octets.some((octet) => !Number.isInteger(octet) || octet < 0 || octet > 255)
  ) {
    return null;
  }
  return octets as [number, number, number, number];
}

function isPrivateIpv4(hostname: string): boolean {
  const octets = parseIpv4(hostname);
  if (!octets) {
    return false;
  }
  const [a, b] = octets;
  return (
    a === 10 ||
    (a === 172 && b >= 16 && b <= 31) ||
    (a === 192 && b === 168) ||
    (a === 169 && b === 254)
  );
}

function targetAddressSpaceForHostname(
  hostname: string,
): TargetAddressSpace | undefined {
  const host = hostname
    .trim()
    .toLowerCase()
    .replace(/^\[|\]$/g, "");
  if (!host) {
    return undefined;
  }
  if (host === "localhost" || host.endsWith(".localhost") || host === "::1") {
    return "loopback";
  }
  const ipv4 = parseIpv4(host);
  if (ipv4?.[0] === 127) {
    return "loopback";
  }
  if (ipv4 && isPrivateIpv4(host)) {
    return "local";
  }
  if (host.endsWith(".local")) {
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

function targetAddressSpaceForUrl(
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
