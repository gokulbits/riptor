import type { PeerInfo } from "../../lib/types";

/** Busiest peers first. */
export const sortPeers = (peers: PeerInfo[]) =>
  [...peers].sort((a, b) => b.downloaded + b.uploaded - (a.downloaded + a.uploaded) || a.addr.localeCompare(b.addr));

/** "1.2.3.4:6881" or "[::1]:6881" to the bare IP, for bans. */
export const peerIp = (addr: string) => addr.replace(/^\[?([^\]]+?)\]?:\d+$/, "$1");

// Intl can be missing region data on some systems.
const regionNames = (() => {
  try {
    return new Intl.DisplayNames(undefined, { type: "region" });
  } catch {
    return null;
  }
})();

export const countryName = (code: string) => {
  try {
    return regionNames?.of(code) ?? code;
  } catch {
    return code;
  }
};

/** Flag SVGs by country code. */
export type Flags = Readonly<Record<string, string>>;

// Windows draws no flag emoji, so the flags ship as SVGs, fetched once when first needed.
let flagSet: Promise<Flags> | null = null;
export const loadFlags = () =>
  (flagSet ??= import("country-flag-icons/string/3x2").then(
    (m) => m as unknown as Flags,
    () => {
      flagSet = null;
      return {};
    },
  ));

const flagUrls = new Map<string, string>();

/** A data URL for the code's flag, or null when there's none. */
export const flagUrl = (flags: Flags, code: string) => {
  if (!/^[A-Z]{2}$/.test(code) || !Object.hasOwn(flags, code) || typeof flags[code] !== "string") return null;
  let url = flagUrls.get(code);
  if (!url) {
    url = `data:image/svg+xml;charset=utf-8,${encodeURIComponent(flags[code])}`;
    flagUrls.set(code, url);
  }
  return url;
};
