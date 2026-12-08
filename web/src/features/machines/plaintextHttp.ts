/**
 * The LAN half of the plaintext-http rule (schemas/plaintext-http-vectors.json),
 * for the one thing the web needs it for: a Runtime Host served over plain
 * http on a private address hands out connect commands that native clients
 * refuse unless the user opted in. The browser is already talking to that
 * address over http, so the command carries the opt-in and says so.
 */

function parseIpv4(host: string): number[] | null {
  const parts = host.split(".");
  if (parts.length !== 4) return null;
  const octets: number[] = [];
  for (const part of parts) {
    if (!/^\d{1,3}$/.test(part) || (part.length > 1 && part.startsWith("0"))) return null;
    const value = Number(part);
    if (value > 255) return null;
    octets.push(value);
  }
  return octets;
}

function parseIpv6(host: string): number[] | null {
  if (!/^[0-9a-f:]+$/.test(host) || !host.includes(":")) return null;
  const halves = host.split("::");
  if (halves.length > 2) return null;
  const head = halves[0] ? halves[0].split(":") : [];
  const tail = halves.length === 2 && halves[1] ? halves[1].split(":") : [];
  const count = head.length + tail.length;
  if (halves.length === 1 ? count !== 8 : count > 7) return null;
  if ([...head, ...tail].some((segment) => segment.length === 0 || segment.length > 4)) return null;
  const zeros = new Array<string>(8 - count).fill("0");
  return [...head, ...zeros, ...tail].map((segment) => parseInt(segment, 16));
}

/** True for RFC1918, link-local and unique-local addresses and `*.local` names. */
export function isLanHost(rawHost: string): boolean {
  let host = rawHost.trim().toLowerCase().replace(/^\[|\]$/g, "");
  if (host.endsWith(".")) host = host.slice(0, -1);
  const v4 = parseIpv4(host);
  if (v4) {
    const [a, b] = v4;
    return a === 10 || (a === 172 && b >= 16 && b <= 31) || (a === 192 && b === 168) || (a === 169 && b === 254);
  }
  const v6 = parseIpv6(host);
  if (v6) {
    const tailscale = v6[0] === 0xfd7a && v6[1] === 0x115c && v6[2] === 0xa1e0;
    return !tailscale && ((v6[0] & 0xffc0) === 0xfe80 || (v6[0] & 0xfe00) === 0xfc00);
  }
  if (!host || host.split(".").some((label) => label === "")) return false;
  return host.endsWith(".local") && host.length > ".local".length;
}

/** A plain-http origin on a private address: native clients need the explicit opt-in. */
export function needsInsecureHttpOptIn(origin: string): boolean {
  try {
    const url = new URL(origin);
    return url.protocol === "http:" && isLanHost(url.hostname);
  } catch {
    return false;
  }
}
