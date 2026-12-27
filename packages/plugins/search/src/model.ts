/**
 * Search's pure rules: the API shape, query and link hygiene, grouping, and the palette's items.
 * No Solid, no DOM — `node --test` runs `model.test.mjs` against this file as it is.
 */

// ── the API ─────────────────────────────────────────────────────────────────

export type ResultKind = "project" | "member" | "domain" | "deployment" | "action";

/** `GET /v1/search?q=&limit=` → `{ q, results }`. */
export interface SearchResult {
  kind: ResultKind | (string & {});
  id: string;
  title: string;
  subtitle: string;
  /** Where it lives in the app; `null` for actions (run through the assistant). */
  href: string | null;
}

export interface SearchResponse {
  q: string;
  results: SearchResult[];
}

/** The server trims a query and keeps its first 256 characters; so does the page. */
export const MAX_QUERY = 256;
/** Results on the page (the server's maximum is 50). */
export const PAGE_LIMIT = 50;
/** Results in the command palette. */
export const PALETTE_LIMIT = 8;

// ── queries and links ───────────────────────────────────────────────────────

/** The query from `?q=` (the first, if repeated): trimmed and capped; `""` when blank. */
export function normalizeQuery(raw: unknown): string {
  const value = Array.isArray(raw) ? raw[0] : raw;
  if (typeof value !== "string") return "";
  return Array.from(value.trim()).slice(0, MAX_QUERY).join("").trim();
}

export function searchPath(q: string, limit: number): string {
  return `/v1/search?q=${encodeURIComponent(q)}&limit=${limit}`;
}

/** The results page for `q`. */
export function searchHref(q: string): string {
  return `/search?q=${encodeURIComponent(q)}`;
}

/**
 * A result's link if it stays inside the app (`/projects/acme`), else `null`: never another
 * origin (`//host`, `https:`), never script (`javascript:`), whatever the index holds.
 */
export function internalHref(href: unknown): string | null {
  if (typeof href !== "string" || !href.startsWith("/")) return null;
  if (href.startsWith("//") || href.startsWith("/\\")) return null;
  // biome-ignore lint/suspicious/noControlCharactersInRegex: control characters are what it refuses
  if (/[\u0000-\u001f\u007f\s]/.test(href)) return null;
  return href;
}

/** The empty state's sentence. */
export function emptyMessage(q: string): string {
  return `No results for "${q}"`;
}

// ── grouping ────────────────────────────────────────────────────────────────

/** The groups, in the order the page shows them. */
export const KINDS: readonly { kind: ResultKind; label: string; singular: string }[] = [
  { kind: "project", label: "Projects", singular: "Project" },
  { kind: "deployment", label: "Deployments", singular: "Deployment" },
  { kind: "domain", label: "Domains", singular: "Domain" },
  { kind: "member", label: "Members", singular: "Member" },
  { kind: "action", label: "Actions", singular: "Action" },
];

/** "Project", "Member"…; an unknown kind reads as itself, capitalized. */
export function kindLabel(kind: string): string {
  const known = KINDS.find((k) => k.kind === kind);
  if (known) return known.singular;
  return kind ? kind.charAt(0).toUpperCase() + kind.slice(1) : "Result";
}

export interface ResultGroup {
  kind: string;
  label: string;
  results: SearchResult[];
}

/** Results by kind, known kinds first in {@link KINDS} order, then others alphabetically. */
export function groupResults(results: readonly SearchResult[]): ResultGroup[] {
  const byKind = new Map<string, SearchResult[]>();
  for (const result of results) {
    const list = byKind.get(result.kind);
    if (list) list.push(result);
    else byKind.set(result.kind, [result]);
  }
  const groups: ResultGroup[] = [];
  for (const k of KINDS) {
    const list = byKind.get(k.kind);
    if (list) groups.push({ kind: k.kind, label: k.label, results: list });
    byKind.delete(k.kind);
  }
  for (const kind of [...byKind.keys()].sort()) {
    groups.push({ kind, label: `${kindLabel(kind)}s`, results: byKind.get(kind) ?? [] });
  }
  return groups;
}

// ── the command palette ─────────────────────────────────────────────────────

export interface PaletteItem {
  label: string;
  hint: string;
  href: string;
}

/**
 * Up to `limit` results as palette entries. A result with a link opens it; an action (no link)
 * opens the results page for it, which says how to run it.
 */
export function paletteItems(
  results: readonly SearchResult[],
  limit = PALETTE_LIMIT,
): PaletteItem[] {
  const items: PaletteItem[] = [];
  for (const r of results) {
    if (items.length >= limit) break;
    const href = internalHref(r.href);
    if (href) items.push({ label: r.title, hint: kindLabel(r.kind), href });
    else if (r.kind === "action")
      items.push({ label: r.title, hint: "Action", href: searchHref(r.title) });
  }
  return items;
}
