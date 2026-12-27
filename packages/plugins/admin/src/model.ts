/**
 * The staff tools' pure rules: API shapes, which tabs a staff member sees, step-up timing and
 * codes, the audit keyset, flag forms and the analytics summary. No Solid, no DOM — `node --test`
 * runs `model.test.mjs` against this file as it is.
 */

// ── the API ─────────────────────────────────────────────────────────────────

export type Scope =
  | "admin:read"
  | "admin:staff"
  | "admin:flags"
  | "admin:billing"
  | "admin:abuse"
  | "admin:apps";
export const SCOPES: readonly Scope[] = [
  "admin:read",
  "admin:staff",
  "admin:flags",
  "admin:billing",
  "admin:abuse",
  "admin:apps",
];

export const SCOPE_LABELS: Record<Scope, string> = {
  "admin:read": "Read the directory, audit log, leads and analytics",
  "admin:staff": "Manage staff",
  "admin:flags": "Manage feature flags",
  "admin:billing": "Grant teams prepaid credit",
  "admin:abuse": "Put teams on hold and release them",
  "admin:apps": "Register and replace apps in the catalogue",
};

export type Totp = "none" | "pending" | "enabled";

/** `GET /v1/admin/me`. Not staff reads exactly like a missing page. */
export type AdminMe =
  | { staff: false }
  | { staff: true; scopes: string[]; totp: Totp; elevated_until: string | null };

/** `POST /v1/admin/totp/enroll`: a fresh secret (base32) and its otpauth:// link, shown once. */
export interface Enrollment {
  secret: string;
  otpauth_url: string;
}

/** `POST /v1/admin/totp/confirm` and `POST /v1/admin/elevate`. */
export interface Elevation {
  elevated_until: string | null;
}

export interface AccountRow {
  id: string;
  name: string;
  email: string | null;
  workspaces: number;
  created_at: string | null;
  deleted_at: string | null;
}

export interface WorkspaceRow {
  id: string;
  slug: string;
  name: string;
  personal: boolean;
  owner_email: string | null;
  members: number;
  created_at: string | null;
  deleted_at: string | null;
}

export interface WorkspaceMember {
  account_id: string;
  name: string;
  email: string | null;
  role: string;
  since: string | null;
}

export interface WorkspaceDetail {
  id: string;
  slug: string;
  name: string;
  personal: boolean;
  sso_provider: string | null;
  created_at: string | null;
  deleted_at: string | null;
  members: WorkspaceMember[];
}

export interface AuditEntry {
  id: string;
  at: string | null;
  workspace_id: string | null;
  actor: unknown;
  action: string;
  target: string | null;
  data: unknown;
}

export interface StaffRow {
  account_id: string;
  email: string | null;
  scopes: string[];
  /** Whether TOTP is enabled. */
  totp: boolean;
  since: string | null;
}

/** `GET /v1/flags/admin`. */
export interface Flag {
  key: string;
  description: string;
  enabled: boolean;
  rollout: number;
  accounts: string[];
  workspaces: string[];
}

/** `GET /v1/contact/leads`. */
export interface Lead {
  id: string;
  reason: string;
  name: string;
  email: string;
  company: string;
  employees: number;
  servers: number;
  kubernetes: boolean;
  message: string;
  created_at: string;
}

/** `GET /v1/analytics/summary?days=`: one row per day and event name. */
export interface AnalyticsRow {
  day: string;
  name: string;
  count: number;
  accounts: number;
  workspaces: number;
}

// ── tabs ────────────────────────────────────────────────────────────────────

export type TabKey =
  | "accounts"
  | "workspaces"
  | "audit"
  | "staff"
  | "flags"
  | "leads"
  | "analytics";

export const TABS: readonly { key: TabKey; label: string; scope: Scope }[] = [
  { key: "accounts", label: "Accounts", scope: "admin:read" },
  { key: "workspaces", label: "Workspaces", scope: "admin:read" },
  { key: "audit", label: "Audit", scope: "admin:read" },
  { key: "staff", label: "Staff", scope: "admin:staff" },
  { key: "flags", label: "Flags", scope: "admin:flags" },
  { key: "leads", label: "Leads", scope: "admin:read" },
  { key: "analytics", label: "Analytics", scope: "admin:read" },
];

/** The tabs a staff member's scopes open, in order. */
export function visibleTabs(scopes: readonly string[]): TabKey[] {
  return TABS.filter((t) => scopes.includes(t.scope)).map((t) => t.key);
}

/** `?tab=` when it is one of `visible`, else the first visible one (`null`: none). */
export function pickTab(requested: unknown, visible: readonly TabKey[]): TabKey | null {
  const wanted = Array.isArray(requested) ? requested[0] : requested;
  return visible.find((t) => t === wanted) ?? visible[0] ?? null;
}

// ── step-up ─────────────────────────────────────────────────────────────────

/** How long an elevated session has left, in ms (0 when none or over). */
export function remainingMs(until: string | null | undefined, now: number): number {
  if (!until) return 0;
  const end = Date.parse(until);
  return Number.isNaN(end) ? 0 : Math.max(0, end - now);
}

/** `29:59`, or `1:00:00` from an hour up. */
export function countdown(ms: number): string {
  const total = Math.max(0, Math.ceil(ms / 1000));
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  const s = total % 60;
  const two = (n: number) => String(n).padStart(2, "0");
  return h > 0 ? `${h}:${two(m)}:${two(s)}` : `${m}:${two(s)}`;
}

/** A code as typed (`123 456`) → its digits. */
export function cleanCode(raw: string): string {
  return raw.replace(/[\s-]/g, "");
}

/** What is wrong with a TOTP code, or `null`. */
export function codeError(raw: string): string | null {
  const code = cleanCode(raw);
  if (!code) return "Enter the 6-digit code from your authenticator app.";
  if (!/^\d{6}$/.test(code)) return "The code is 6 digits.";
  return null;
}

/** Whether a refusal means "enter a TOTP code first" (the session is not, or no longer, elevated). */
export function needsStepUp(error: unknown): boolean {
  if (!error || typeof error !== "object") return false;
  const e = error as { status?: unknown; detail?: unknown; message?: unknown };
  const text = `${typeof e.detail === "string" ? e.detail : ""} ${typeof e.message === "string" ? e.message : ""}`;
  return e.status === 403 && /step-up required/i.test(text);
}

/** A base32 secret in groups of four, easier to type into an authenticator. */
export function groupSecret(secret: string): string {
  return (secret.replace(/\s/g, "").match(/.{1,4}/g) ?? []).join(" ");
}

// ── audit ───────────────────────────────────────────────────────────────────

/** The server returns at most this many entries a page. */
export const AUDIT_PAGE = 100;

export interface AuditFilter {
  workspace: string;
  action: string;
}

/** `/v1/admin/audit?…` for a filter and an optional keyset cursor (RFC 3339). */
export function auditPath(filter: AuditFilter, before?: string | null): string {
  const params = new URLSearchParams();
  if (filter.workspace.trim()) params.set("workspace", filter.workspace.trim());
  if (filter.action.trim()) params.set("action", filter.action.trim());
  if (before) params.set("before", before);
  const query = params.toString();
  return query ? `/v1/admin/audit?${query}` : "/v1/admin/audit";
}

/** The cursor for the next (older) page: the last entry's time, or `null` at the end. */
export function nextBefore(page: readonly Pick<AuditEntry, "at">[]): string | null {
  if (page.length < AUDIT_PAGE) return null;
  return page.at(-1)?.at ?? null;
}

/** Who did it: an account id, "API key", "Assistant for …", "System". */
export function actorLabel(actor: unknown): string {
  if (typeof actor === "string") return actor;
  if (!actor || typeof actor !== "object") return "—";
  const a = actor as Record<string, unknown>;
  const id = (v: unknown) => (typeof v === "string" ? v : "");
  switch (a.kind) {
    case "account":
      return id(a.account) || "Account";
    case "api_key":
      return `API key ${id(a.key)}${a.account ? ` (${id(a.account)})` : ""}`.trim();
    case "assistant":
      return `Assistant for ${id(a.on_behalf_of) || "someone"}`;
    case "system":
      return "System";
    case "anonymous":
      return "Anonymous";
    default:
      return typeof a.kind === "string" ? a.kind : "—";
  }
}

/** A short one-line rendering of an entry's data. */
export function dataSummary(data: unknown, max = 120): string {
  if (data === null || data === undefined) return "";
  const text = typeof data === "string" ? data : JSON.stringify(data);
  if (!text || text === "{}") return "";
  return text.length > max ? `${text.slice(0, max - 1)}…` : text;
}

// ── flags ───────────────────────────────────────────────────────────────────

export const MAX_FLAG_IDS = 500;

/** What is wrong with a new flag's key (`[a-z0-9_.-]{1,64}`), or `null`. */
export function flagKeyError(key: string): string | null {
  if (!key) return "Enter a key.";
  if (key.length > 64) return "Keep the key to 64 characters.";
  if (!/^[a-z0-9_.-]+$/.test(key))
    return "Use lowercase letters, digits, dots, dashes and underscores.";
  return null;
}

/** Ids from a textarea (commas, spaces or lines), deduplicated in order. */
export function parseIds(text: string): string[] {
  const out: string[] = [];
  for (const id of text.split(/[\s,]+/)) if (id && !out.includes(id)) out.push(id);
  return out;
}

/** A rollout percentage as typed, or `null` when it is not a whole number 0–100. */
export function parseRollout(raw: string): number | null {
  const text = raw.trim();
  if (!/^\d{1,3}$/.test(text)) return null;
  const n = Number(text);
  return n <= 100 ? n : null;
}

export interface FlagForm {
  key: string;
  description: string;
  enabled: boolean;
  rollout: string;
  accounts: string;
  workspaces: string;
}

export function flagForm(flag?: Flag): FlagForm {
  return {
    key: flag?.key ?? "",
    description: flag?.description ?? "",
    enabled: flag?.enabled ?? false,
    rollout: String(flag?.rollout ?? 0),
    accounts: (flag?.accounts ?? []).join("\n"),
    workspaces: (flag?.workspaces ?? []).join("\n"),
  };
}

export type FlagErrors = Partial<Record<"key" | "rollout" | "accounts" | "workspaces", string>>;

export function flagErrors(form: FlagForm, isNew: boolean): FlagErrors {
  const errors: FlagErrors = {};
  const keyError = isNew ? flagKeyError(form.key.trim()) : null;
  if (keyError) errors.key = keyError;
  if (parseRollout(form.rollout) === null) errors.rollout = "A whole number from 0 to 100.";
  for (const list of ["accounts", "workspaces"] as const) {
    if (parseIds(form[list]).length > MAX_FLAG_IDS) errors[list] = `At most ${MAX_FLAG_IDS} ids.`;
  }
  return errors;
}

/** `PUT /v1/flags/admin/{key}`'s body. */
export function flagBody(form: FlagForm): Omit<Flag, "key"> {
  return {
    description: form.description.trim(),
    enabled: form.enabled,
    rollout: parseRollout(form.rollout) ?? 0,
    accounts: parseIds(form.accounts),
    workspaces: parseIds(form.workspaces),
  };
}

/** "On for everyone", "On for 25%", "On for 3 accounts", "Off". */
export function flagState(
  flag: Pick<Flag, "enabled" | "rollout" | "accounts" | "workspaces">,
): string {
  if (!flag.enabled) return "Off";
  const parts: string[] = [];
  if (flag.rollout >= 100) return "On for everyone";
  if (flag.rollout > 0) parts.push(`${flag.rollout}%`);
  const n = flag.accounts.length;
  const w = flag.workspaces.length;
  if (n) parts.push(`${n} account${n === 1 ? "" : "s"}`);
  if (w) parts.push(`${w} workspace${w === 1 ? "" : "s"}`);
  return parts.length ? `On for ${parts.join(" + ")}` : "On for nobody yet";
}

// ── analytics ───────────────────────────────────────────────────────────────

export interface EventSeries {
  name: string;
  total: number;
  /** The most distinct accounts (workspaces) on any one day. */
  peakAccounts: number;
  peakWorkspaces: number;
  /** Per day, oldest first, aligned with the summary's `days`. */
  counts: number[];
}

/** The `days` dates (YYYY-MM-DD, UTC) ending with `today`, oldest first. */
export function dayRange(days: number, today: Date): string[] {
  const out: string[] = [];
  const end = Date.UTC(today.getUTCFullYear(), today.getUTCMonth(), today.getUTCDate());
  for (let i = days - 1; i >= 0; i--)
    out.push(new Date(end - i * 86_400_000).toISOString().slice(0, 10));
  return out;
}

/** Rows per event name, busiest first, with a count per day for a sparkline. */
export function summarize(
  rows: readonly AnalyticsRow[],
  days: number,
  today: Date,
): { days: string[]; series: EventSeries[] } {
  const range = dayRange(days, today);
  const index = new Map(range.map((d, i) => [d, i]));
  const byName = new Map<string, EventSeries>();
  for (const row of rows) {
    let s = byName.get(row.name);
    if (!s) {
      s = {
        name: row.name,
        total: 0,
        peakAccounts: 0,
        peakWorkspaces: 0,
        counts: range.map(() => 0),
      };
      byName.set(row.name, s);
    }
    s.total += row.count;
    s.peakAccounts = Math.max(s.peakAccounts, row.accounts);
    s.peakWorkspaces = Math.max(s.peakWorkspaces, row.workspaces);
    const i = index.get(row.day.slice(0, 10));
    if (i !== undefined) s.counts[i] = (s.counts[i] ?? 0) + row.count;
  }
  const series = [...byName.values()].sort(
    (a, b) => b.total - a.total || a.name.localeCompare(b.name),
  );
  return { days: range, series };
}

/** An SVG polyline path for `values` in a `width`×`height` box (flat line when all equal). */
export function sparkline(values: readonly number[], width: number, height: number): string {
  if (values.length === 0) return "";
  const max = Math.max(...values);
  const step = values.length > 1 ? width / (values.length - 1) : 0;
  const y = (v: number) => (max > 0 ? height - (v / max) * height : height);
  const round = (n: number) => Math.round(n * 100) / 100;
  return values.map((v, i) => `${i === 0 ? "M" : "L"}${round(i * step)},${round(y(v))}`).join("");
}

// ── billing (spec 006 decision 8) ───────────────────────────────────────────

/** `GET /v1/billing/admin/{workspace}`. Money is integer cents. */
export interface BillingDetail {
  workspace: string;
  hold: { reason: string; by: string; at: string } | null;
  credit_minor: number;
  grants: { amount_minor: number; reason: string; entry: string; by: string; at: string }[];
  /** This period, in enough detail to explain a charge (spec 013); absent on older servers. */
  plan?: string;
  period?: { start: string; end: string };
  lines?: { meter: string; used: number; included: number; overage_minor: number }[];
  spent_minor?: number;
  /** Builders and their active minutes this period, aggregate only. */
  builders?: { count: number; active_minutes: number };
  clusters?: { cluster: string; node_minutes: number; fee_minor: number }[];
  /** Usage rows not yet taken by the payments provider, and rows it refused. */
  unreported?: number;
  refused?: number;
}

/** A period line worth a staff member's attention: something was used or charged. */
export function periodLines(
  detail: Pick<BillingDetail, "lines">,
): NonNullable<BillingDetail["lines"]> {
  return (detail.lines ?? []).filter((l) => l.used > 0 || l.overage_minor > 0);
}

/** The largest single grant (the server enforces the same). */
export const MAX_GRANT_MINOR = 1_000_000;

const USD = new Intl.NumberFormat("en-US", {
  style: "currency",
  currency: "USD",
  minimumFractionDigits: 2,
  maximumFractionDigits: 2,
});

/** Cents as dollars: `$1,234.50`. */
export function dollars(minor: unknown): string {
  return typeof minor === "number" && Number.isFinite(minor) ? USD.format(minor / 100) : "—";
}

/** Dollars typed by a person (`20`, `20.5`, `$1,000`) as cents; `null` when it is not money. */
export function centsFrom(text: string): number | null {
  const t = text.trim().replace(/^\$/, "").replace(/,/g, "");
  if (!/^\d+(\.\d{1,2})?$/.test(t)) return null;
  const [whole = "0", fraction = ""] = t.split(".");
  return Number(whole) * 100 + Number(fraction.padEnd(2, "0"));
}

/** A fresh idempotency key for one intended grant (`[a-z0-9]`, 32 characters). */
export function grantKey(random?: Uint8Array): string {
  const bytes = random ?? crypto.getRandomValues(new Uint8Array(32));
  const alphabet = "abcdefghijklmnopqrstuvwxyz0123456789";
  let key = "";
  for (let i = 0; i < 32; i++) key += alphabet.charAt((bytes[i] ?? 0) % alphabet.length);
  return key;
}
