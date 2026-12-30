import { lookup as systemLookup } from "node:dns/promises";

const METADATA_HOSTS: Record<string, true> = {
  "metadata.google.internal": true,
  "metadata.goog": true,
};

export const MAX_REDIRECTS = 3;

export type HostGate =
  | { readonly kind: "public" }
  | { readonly kind: "listed"; readonly hosts: ReadonlySet<string> };

export function hostOf(url: string): string {
  try {
    return new URL(url).hostname.toLowerCase();
  } catch {
    return "";
  }
}

export function bareHost(host: string): string {
  return host.replace(/^\[|\]$/g, "");
}

/// Expand a v6 literal to its eight 16-bit segments, or null when malformed.
/// The shape the text arrives in cannot be trusted: a URL parser hands back
/// `::ffff:127.0.0.1` in one case and `::ffff:7f00:1` in another, and both
/// are the same address.
export function expandV6(bare: string): string[] | null {
  let head = bare;
  const embedded = /(\d{1,3}\.\d{1,3}\.\d{1,3}\.\d{1,3})$/.exec(bare);
  if (embedded !== null) {
    const o = embedded[1].split(".").map(Number);
    head = bare.slice(0, bare.length - embedded[1].length);
    head += `${((o[0] << 8) | o[1]).toString(16)}:${((o[2] << 8) | o[3]).toString(16)}`;
  }
  const halves = head.split("::");
  if (halves.length > 2) {
    return null;
  }
  const parse = (part: string): string[] | null => {
    if (part === "") {
      return [];
    }
    const segs = part.split(":");
    if (segs.some((s) => !/^[0-9a-f]{1,4}$/.test(s))) {
      return null;
    }
    return segs.map((s) => s.replace(/^0+(?=.)/, ""));
  };
  const left = parse(halves[0]);
  const right = halves.length === 2 ? parse(halves[1]) : [];
  if (left === null || right === null) {
    return null;
  }
  if (halves.length === 1) {
    return left.length === 8 ? left : null;
  }
  const fill = 8 - left.length - right.length;
  if (fill < 1) {
    return null;
  }
  return [...left, ...Array<string>(fill).fill("0"), ...right];
}

/// Loopback, RFC1918, link-local, 0.0.0.0/8, CGNAT (100.64.0.0/10) and
/// broadcast. A non-literal is malformed input and is refused too.
export function isBlockedV4(addr: string): boolean {
  const m = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/.exec(addr);
  if (m === null) {
    return true;
  }
  const octets = m.slice(1).map(Number);
  if (octets.some((n) => n > 255)) {
    return true;
  }
  const [a, b] = octets;
  return (
    a === 0 ||
    a === 127 ||
    a === 10 ||
    (a === 172 && b >= 16 && b <= 31) ||
    (a === 192 && b === 168) ||
    (a === 169 && b === 254) ||
    (a === 100 && b >= 64 && b <= 127) ||
    (a === 255 && b === 255)
  );
}

function v4FromSegments(hiSeg: string, loSeg: string): string {
  const hi = Number.parseInt(hiSeg, 16);
  const lo = Number.parseInt(loSeg, 16);
  return `${hi >> 8}.${hi & 0xff}.${lo >> 8}.${lo & 0xff}`;
}

/// IPv4-mapped (`::ffff:127.0.0.1`), IPv4-compatible (`::127.0.0.1`) and
/// NAT64 (`64:ff9b::7f00:1`) forms all reach an IPv4 target, so each is
/// unwrapped before the IPv4 range check. `::1` answers as loopback before
/// the compatible unwrap, which would otherwise read it as 0.0.0.1.
export function isBlockedV6(addr: string): boolean {
  const bare = bareHost(addr.toLowerCase());
  const seg = expandV6(bare);
  if (seg === null) {
    return true;
  }
  const zero = (parts: string[]): boolean => parts.every((s) => s === "0");
  const mapped = zero(seg.slice(0, 5)) && seg[5] === "ffff";
  const compatible = zero(seg.slice(0, 6)) && !zero(seg.slice(6));
  const nat64 = seg[0] === "64" && seg[1] === "ff9b" && zero(seg.slice(2, 6));
  if (mapped || compatible || nat64) {
    if (seg[6] === "0" && seg[7] === "1") {
      return true;
    }
    return isBlockedV4(v4FromSegments(seg[6], seg[7]));
  }
  if (zero(seg)) {
    return true;
  }
  if (seg[0] === "0" && seg.slice(1).every((s, i) => i === 6 && s === "0") && seg[7] === "1") {
    return true;
  }
  const first = Number.parseInt(seg[0], 16);
  // fc00::/7 unique-local, fe80::/10 unicast link-local.
  return (first & 0xfe00) === 0xfc00 || (first & 0xffc0) === 0xfe80;
}

export function isBlockedAddr(addr: string): boolean {
  return addr.includes(":") ? isBlockedV6(addr) : isBlockedV4(addr);
}

/// Literal-only check, no resolver involved: an address written directly in
/// the URL, a loopback name, or a metadata hostname.
export function isBlockedLiteral(host: string): boolean {
  const bare = bareHost(host);
  if (bare === "" || bare === "localhost" || bare.endsWith(".localhost")) {
    return true;
  }
  if (METADATA_HOSTS[bare] === true) {
    return true;
  }
  if (bare.includes(":")) {
    return isBlockedV6(bare);
  }
  if (/^[\d.]+$/.test(bare)) {
    return isBlockedV4(bare);
  }
  return false;
}

type Resolver = (hostname: string) => Promise<Array<{ address: string }>>;

export async function assertAllowed(
  url: string,
  gate: HostGate,
  resolve: Resolver = (hostname) => systemLookup(hostname, { all: true }),
): Promise<void> {
  const hostname = hostOf(url);
  const host = bareHost(hostname);
  if (gate.kind === "listed") {
    if (!gate.hosts.has(host)) {
      throw new Error(`${hostname} is not in browser.allowHosts`);
    }
    return;
  }
  if (isBlockedLiteral(host)) {
    throw new Error(`browser_read blocked network target: ${url.slice(0, 200)}`);
  }
  let addrs: Array<{ address: string }>;
  try {
    addrs = await resolve(host);
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    throw new Error(`browser_read cannot resolve ${host}: ${message}`);
  }
  if (addrs.length === 0) {
    throw new Error(`browser_read cannot resolve ${host}`);
  }
  if (addrs.some((entry) => isBlockedAddr(entry.address))) {
    throw new Error(`browser_read blocked network target: ${host}`);
  }
}

/// Next hop for one response. `null` means this response is final. A hop that
/// is not http(s), or that fails [`assertAllowed`], throws: a redirect must
/// never hand the child an address the initial URL could not have asked for.
export async function nextHop(
  status: number,
  location: string | null,
  current: string,
  gate: HostGate,
  resolve?: Resolver,
): Promise<string | null> {
  if (location === null || status < 300 || status >= 400) {
    return null;
  }
  const next = new URL(location, current);
  if (next.protocol !== "http:" && next.protocol !== "https:") {
    throw new Error(`browser_read blocked redirect scheme: ${next.protocol}`);
  }
  const target = next.toString();
  await assertAllowed(target, gate, resolve);
  return target;
}
