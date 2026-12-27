/**
 * The framework's view model (kit 0.3.0) and the pure rules for showing it: which links are safe,
 * where they go, how plain values read. No Solid, no DOM, no fetching — the renderer (`render.tsx`)
 * is a function of these, and `node --test` runs `model.test.mjs` against this file as it is (type
 * annotations only, so Node strips them).
 *
 * The server has already validated and sanitised every view (fail-closed, masked values are dots,
 * socket URLs are empty). Everything here still assumes the opposite: any field may be missing or
 * of the wrong type, and a link is only rendered when it passes {@link safeHref}.
 */

// ── the view ────────────────────────────────────────────────────────────────

/** The 22 node kinds of kit 0.3.0, in the kit's order. */
export const NODE_KINDS = [
  "heading",
  "text",
  "link",
  "field",
  "list",
  "card",
  "badge",
  "console-mount",
  "action",
  "section",
  "grid",
  "detail-list",
  "status-badge",
  "alert",
  "button-link",
  "console-v2-panel",
  "connection-panel",
  "nav",
  "table",
  "key-value",
  "log-stream",
  "metric",
] as const;

export type NodeKind = (typeof NODE_KINDS)[number];

/** A value a cell or a field may hold. */
export type Plain = string | number | boolean | null;

export interface HeadingNode {
  kind: "heading";
  level: 1 | 2 | 3;
  text: string;
}
export interface TextNode {
  kind: "text";
  text: string;
}
export interface LinkNode {
  kind: "link";
  href: string;
  label: string;
}
export interface FieldNode {
  kind: "field";
  label: string;
  value: Plain;
}
export interface ListNode {
  kind: "list";
  items: ViewNode[];
}
export interface CardNode {
  kind: "card";
  title: string;
  body: ViewNode[];
}
export interface BadgeNode {
  kind: "badge";
  tone: "ok" | "warn" | "error" | "neutral";
  text: string;
}
export interface ConsoleMountNode {
  kind: "console-mount";
  projectName: string;
}
export interface ActionNode {
  kind: "action";
  label: string;
  route: string;
}
export interface SectionNode {
  kind: "section";
  title?: string | null;
  description?: string | null;
  body: ViewNode[];
}
export interface GridNode {
  kind: "grid";
  columns: 1 | 2 | 3;
  items: ViewNode[];
}
export interface DetailRow {
  label: string;
  value: Plain;
  href?: string | null;
}
export interface DetailListNode {
  kind: "detail-list";
  rows: DetailRow[];
}
export interface StatusBadgeNode {
  kind: "status-badge";
  status: "active" | "provisioning" | "dangling" | "archived";
  label: string;
}
export interface AlertNode {
  kind: "alert";
  tone: "info" | "warn" | "error";
  title: string;
  body?: string | null;
}
export interface ButtonLinkNode {
  kind: "button-link";
  label: string;
  href: string;
  variant: "default" | "outline" | "ghost";
  external?: boolean | null;
}
export interface ConsoleV2PanelNode {
  kind: "console-v2-panel";
  panel: "plan" | "workers" | "profile-hooks" | "checkpoints" | "mcp" | "commands";
  data?: unknown;
}
export interface ConnectionPanelNode {
  kind: "connection-panel";
  scope: "project" | "workspace";
  connection: Record<string, unknown>;
  affordances: unknown[];
}
export interface NavLink {
  href: string;
  label: string;
  active: boolean;
  group?: string | null;
}
export interface NavNode {
  kind: "nav";
  items: NavLink[];
}
export interface TableColumn {
  key: string;
  label: string;
}
export interface TableNode {
  kind: "table";
  columns: TableColumn[];
  rows: Record<string, Plain>[];
  rowHref?: (string | null)[] | null;
  emptyText?: string | null;
}
export interface KeyValueRow {
  key: string;
  value: Plain;
  masked?: boolean | null;
}
export interface KeyValueNode {
  kind: "key-value";
  rows: KeyValueRow[];
}
export interface LogStreamNode {
  kind: "log-stream";
  streamId: string;
}
export interface MetricNode {
  kind: "metric";
  label: string;
  value: string | number;
  delta?: { value: Plain; direction: "up" | "down" | "flat" } | null;
}

export type ViewNode =
  | HeadingNode
  | TextNode
  | LinkNode
  | FieldNode
  | ListNode
  | CardNode
  | BadgeNode
  | ConsoleMountNode
  | ActionNode
  | SectionNode
  | GridNode
  | DetailListNode
  | StatusBadgeNode
  | AlertNode
  | ButtonLinkNode
  | ConsoleV2PanelNode
  | ConnectionPanelNode
  | NavNode
  | TableNode
  | KeyValueNode
  | LogStreamNode
  | MetricNode;

/** The node of one kind. */
export type NodeOf<K extends NodeKind> = Extract<ViewNode, { kind: K }>;

/** What arrives when the kind is not one of {@link NODE_KINDS} (never, if the server did its job). */
export interface UnknownNode {
  kind: string;
}

export interface View {
  route: string;
  title: string;
  tier: "cached" | "live";
  nodes: ViewNode[];
}

// ── the API ─────────────────────────────────────────────────────────────────

/** Every answer that is not a view, as the server names it. */
export type ProblemState = "not-configured" | "not-found" | "refused" | "cannot-connect";

export interface Problem {
  state: ProblemState;
  reason?: string | null;
  issues?: string[] | null;
}

/** `GET /v1/surfaces/view`. */
export type ViewAnswer = { state: "ok"; view: View } | Problem;

export interface SurfacePage {
  id: string;
  title?: string | null;
  route?: string | null;
  tier?: string | null;
  nav?: unknown;
  plugin?: string | null;
}

/** `GET /v1/surfaces/pages`. */
export type PagesAnswer = { state: "ok" | "empty"; pages: SurfacePage[] } | Problem;

// ── links ───────────────────────────────────────────────────────────────────

const SAFE_START = /^(\/|https?:|mailto:|#|\?)/i;

/** True when a string holds a control character (a browser drops tabs and newlines in URLs). */
function hasControl(value: string): boolean {
  for (const char of value) {
    const code = char.charCodeAt(0);
    if (code < 0x20 || code === 0x7f) return true;
  }
  return false;
}

/**
 * The link to render, or `null`: an internal path, `http(s):`, `mailto:`, a `#fragment` or a
 * `?query` — never `javascript:`, `data:` or another scheme. Stricter than the start alone: no
 * protocol-relative `//host`, no backslashes and no control characters, which browsers would
 * otherwise read their own way.
 */
export function safeHref(href: unknown): string | null {
  if (typeof href !== "string") return null;
  const h = href.trim();
  if (!SAFE_START.test(h) || hasControl(h) || h.includes("\\")) return null;
  if (h.startsWith("//")) return null;
  return h;
}

/** Where a link from a view goes. */
export type Target =
  /** A page of the app: shown here, in this dashboard (`?route=`). */
  | { kind: "route"; route: string }
  /** Another site (or a mail address). */
  | { kind: "external"; href: string }
  /** A fragment of this page. */
  | { kind: "anchor"; href: string };

/** The path of a route, without its query or fragment. */
function pathOf(route: string): string {
  return route.split(/[?#]/, 1)[0] || "/";
}

/**
 * Resolves a link against the route on screen. Internal paths are the app's own routes, so they
 * stay in this dashboard; a bare `?query` keeps the current path. `null` when it is not safe.
 */
export function target(href: unknown, current: string): Target | null {
  const h = safeHref(href);
  if (h === null) return null;
  if (h.startsWith("/")) return { kind: "route", route: h };
  if (h.startsWith("?")) return { kind: "route", route: `${pathOf(current)}${h}` };
  if (h.startsWith("#")) return { kind: "anchor", href: h };
  return { kind: "external", href: h };
}

/** The route this page shows: an internal path of at most 512 characters, else `/`. */
export function normalizeRoute(route: unknown): string {
  if (typeof route !== "string") return "/";
  const r = route.trim();
  const ok =
    r.startsWith("/") &&
    !r.startsWith("//") &&
    !r.includes("\\") &&
    !hasControl(r) &&
    r.length <= 512;
  return ok ? r : "/";
}

/** An `action` node's route when it is internal (a path, no scheme), else `null`. */
export function actionRoute(route: unknown): string | null {
  if (typeof route !== "string") return null;
  const r = route.trim();
  return normalizeRoute(r) === r && !r.includes(":") ? r : null;
}

/** This page's own URL for one route of the app, in one environment ("" = the default). */
export function surfaceHref(slug: string, route: string, env = ""): string {
  const query = new URLSearchParams();
  if (route !== "/") query.set("route", route);
  if (env) query.set("env", env);
  const qs = query.toString();
  return `/projects/${encodeURIComponent(slug)}/surfaces${qs ? `?${qs}` : ""}`;
}

// ── values ──────────────────────────────────────────────────────────────────

/** A string field, or "" when it is not a string (numbers read as text too). */
export function str(value: unknown): string {
  if (typeof value === "string") return value;
  if (typeof value === "number" && Number.isFinite(value)) return String(value);
  return "";
}

/** The child nodes of a node: only objects with a string `kind` survive. */
export function children(value: unknown): (ViewNode | UnknownNode)[] {
  if (!Array.isArray(value)) return [];
  return value.filter(
    (item): item is ViewNode | UnknownNode =>
      typeof item === "object" &&
      item !== null &&
      !Array.isArray(item) &&
      typeof (item as { kind?: unknown }).kind === "string",
  );
}

/** The objects of a list field (table rows, nav items…); anything else is dropped. */
export function records(value: unknown): Record<string, unknown>[] {
  if (!Array.isArray(value)) return [];
  return value.filter(
    (item): item is Record<string, unknown> =>
      typeof item === "object" && item !== null && !Array.isArray(item),
  );
}

export function isKnownKind(kind: unknown): kind is NodeKind {
  return typeof kind === "string" && (NODE_KINDS as readonly string[]).includes(kind);
}

/** A plain value as text: "—" for nothing, "Yes"/"No" for booleans, a summary for structures. */
export function plain(value: unknown): string {
  if (value === null || value === undefined || value === "") return "—";
  if (typeof value === "boolean") return value ? "Yes" : "No";
  if (typeof value === "number") return Number.isFinite(value) ? String(value) : "—";
  if (typeof value === "string") return value;
  return brief(value);
}

/** What a masked value always shows, whatever was sent. */
export const MASK = "••••••••";

/** A key-value row's value: dots when it is masked. */
export function shownValue(row: { value?: unknown; masked?: unknown }): string {
  return row.masked === true ? MASK : plain(row.value);
}

const NAME_KEYS = ["title", "name", "label", "id"];

/** One short line for any JSON value: strings clipped, structures counted or named. */
export function brief(value: unknown, max = 120): string {
  if (value === null || value === undefined) return "—";
  if (typeof value === "string") return value.length > max ? `${value.slice(0, max - 1)}…` : value;
  if (typeof value === "number" || typeof value === "boolean") return plain(value);
  if (Array.isArray(value)) return value.length === 1 ? "1 item" : `${value.length} items`;
  if (typeof value === "object") {
    const record = value as Record<string, unknown>;
    for (const key of NAME_KEYS) {
      const name = record[key];
      if (typeof name === "string" && name) return brief(name, max);
    }
    const n = Object.keys(record).length;
    return n === 1 ? "1 field" : `${n} fields`;
  }
  return "—";
}

export interface Fact {
  key: string;
  text: string;
}

/** A compact, read-only summary of any JSON: at most `limit` facts, nested values counted. */
export function summarize(data: unknown, limit = 8): { facts: Fact[]; more: number } {
  let entries: [string, unknown][];
  if (Array.isArray(data)) entries = data.map((item, i) => [`#${i + 1}`, item]);
  else if (typeof data === "object" && data !== null) entries = Object.entries(data);
  else if (data === undefined || data === null) entries = [];
  else entries = [["value", data]];
  return {
    facts: entries.slice(0, limit).map(([key, value]) => ({ key, text: brief(value) })),
    more: Math.max(0, entries.length - limit),
  };
}

/** A reason from the server as a sentence: capitalised, with a full stop. */
export function sentence(text: unknown): string {
  const t = str(text).trim();
  if (!t) return "";
  const s = t.charAt(0).toUpperCase() + t.slice(1);
  return /[.!?]$/.test(s) ? s : `${s}.`;
}

// ── tones ───────────────────────────────────────────────────────────────────

/** The UI kit's badge tones, by name (the kit's own type, without importing it here). */
export type Tone = "neutral" | "primary" | "success" | "warning" | "danger" | "info";

export function badgeTone(tone: unknown): Tone {
  if (tone === "ok") return "success";
  if (tone === "warn") return "warning";
  if (tone === "error") return "danger";
  return "neutral";
}

export function statusTone(status: unknown): Tone {
  if (status === "active") return "success";
  if (status === "provisioning") return "info";
  if (status === "dangling") return "warning";
  return "neutral";
}

export function alertTone(tone: unknown): "info" | "warning" | "danger" {
  if (tone === "warn") return "warning";
  if (tone === "error") return "danger";
  return "info";
}

export function buttonVariant(variant: unknown): "default" | "secondary" | "ghost" {
  if (variant === "outline") return "secondary";
  if (variant === "ghost") return "ghost";
  return "default";
}

/** 1, 2 or 3 columns; anything else is one. */
export function columns(value: unknown): 1 | 2 | 3 {
  return value === 2 || value === 3 ? value : 1;
}

/** 1, 2 or 3; anything else reads as a level-2 heading. */
export function headingLevel(value: unknown): 1 | 2 | 3 {
  return value === 1 || value === 3 ? value : 2;
}

/** `table[key]`, own entries only: a server string like "constructor" is not a label. */
function lookup<T>(table: Record<string, T>, key: unknown): T | undefined {
  return typeof key === "string" && Object.hasOwn(table, key) ? table[key] : undefined;
}

const PANEL_LABEL: Record<string, string> = {
  plan: "Plan",
  workers: "Workers",
  "profile-hooks": "Profile hooks",
  checkpoints: "Checkpoints",
  mcp: "MCP servers",
  commands: "Commands",
};

/** A console panel's title. */
export function panelLabel(panel: unknown): string {
  return lookup(PANEL_LABEL, panel) ?? (str(panel) || "Panel");
}

// ── grouping ────────────────────────────────────────────────────────────────

/** Items in their order of appearance, grouped by a label (`null` = no group). */
export function groupBy<T>(items: T[], group: (item: T) => string | null): [string | null, T[]][] {
  const groups = new Map<string | null, T[]>();
  for (const item of items) {
    const key = group(item);
    const list = groups.get(key);
    if (list) list.push(item);
    else groups.set(key, [item]);
  }
  return [...groups.entries()];
}

/** A page of the side nav. */
export interface NavPage {
  id: string;
  title: string;
  route: string;
  live: boolean;
  group: string | null;
  plugin: string | null;
}

/**
 * The pages to list beside the view: the ones with an internal route that the app does not hide
 * from its nav (`nav: false`), ordered by `nav.order` when it has one, grouped by `nav.group`.
 */
export function navPages(pages: unknown): [string | null, NavPage[]][] {
  const list = records(pages)
    .filter((p) => p.nav !== false && typeof p.id === "string")
    .map((p, index) => {
      const nav =
        typeof p.nav === "object" && p.nav !== null ? (p.nav as Record<string, unknown>) : {};
      const route = normalizeRoute(p.route);
      return {
        index,
        order: typeof nav.order === "number" ? nav.order : Number.POSITIVE_INFINITY,
        page: {
          id: p.id as string,
          title: str(p.title) || str(nav.label) || route,
          route,
          live: p.tier === "live",
          group: str(nav.group) || null,
          plugin: str(p.plugin) || null,
        },
        // A page whose route is missing or not an internal path cannot be opened here.
        valid: typeof p.route === "string" && route === p.route.trim(),
      };
    })
    .filter((p) => p.valid)
    .sort((a, b) => a.order - b.order || a.index - b.index)
    .map((p) => p.page);
  return groupBy(list, (p) => p.group);
}
