// The apps catalogue's model (spec 021): pure functions, run by `node --test` against this file as
// it is.

/** `soon` (announced), `beta` (usable, not final) or `live` (generally available). */
export type CatalogStatus = "soon" | "beta" | "live";

/** One app of `GET /v1/apps`: its manifest's card, its status and where it is served. */
export interface CatalogEntry {
  id: string;
  name: string;
  description: string;
  /** `owner/name`. */
  repo: string;
  /** An SPDX expression. */
  license: string;
  /** `global` (one deployment per environment) or `per_tenant`. */
  modes: string[];
  catalog: {
    title: string;
    tagline: string;
    /** A lucide icon name; the console shows the title's initials instead. */
    icon: string;
    /** A category slug: `developer-tools`. */
    category: string;
    status?: CatalogStatus | null;
  };
  status: CatalogStatus | string;
  /** The production address, once a route serves one. */
  url: string | null;
  /** `directory` (the installation's catalogue) or `registered` (through the API). */
  source: string;
}

/** A status as the card says it, with the tone of the console's status vocabulary. */
export function statusOf(status: string): {
  label: string;
  tone: "neutral" | "info" | "success";
} {
  if (status === "live") return { label: "Live", tone: "success" };
  if (status === "beta") return { label: "Beta", tone: "info" };
  if (status === "soon") return { label: "Coming soon", tone: "neutral" };
  return { label: status, tone: "neutral" };
}

const RANK: Record<string, number> = { live: 0, beta: 1, soon: 2 };

/** Live apps first, then beta, then announced; by title within each. */
export function sortEntries(entries: CatalogEntry[]): CatalogEntry[] {
  return [...entries].sort(
    (a, b) =>
      (RANK[a.status] ?? 3) - (RANK[b.status] ?? 3) ||
      a.catalog.title.localeCompare(b.catalog.title),
  );
}

/** `developer-tools` → `Developer tools`. */
export function categoryLabel(slug: string): string {
  const words = slug.replace(/[-_]+/g, " ").trim();
  return words ? words.charAt(0).toUpperCase() + words.slice(1) : "Other";
}

/** The categories the entries use, by label. */
export function categories(entries: CatalogEntry[]): string[] {
  return [...new Set(entries.map((e) => e.catalog.category).filter(Boolean))].sort((a, b) =>
    categoryLabel(a).localeCompare(categoryLabel(b)),
  );
}

/** How an app is deployed, in words. */
export function modeLabel(mode: string): string {
  if (mode === "global") return "One deployment per environment";
  if (mode === "per_tenant") return "One deployment per tenant";
  return mode;
}

/** Up to two initials of a title, for its tile: `Acme Shop` → `AS`. */
export function initials(title: string): string {
  const words = title.split(/\s+/).filter((w) => /[\p{L}\p{N}]/u.test(w));
  return words
    .slice(0, 2)
    .map((w) => [...w].find((c) => /[\p{L}\p{N}]/u.test(c)) ?? "")
    .join("")
    .toUpperCase();
}

/** Where an app can be opened: its production address, once it is not just announced. */
export function openUrl(entry: CatalogEntry): string | null {
  return entry.status !== "soon" && entry.url?.startsWith("https://") ? entry.url : null;
}
