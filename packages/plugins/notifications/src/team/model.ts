// The shapes of a team's notification channels, rules and delivery log, as the API answers them
// (spec 038 / H17), and the small rules the pages share.

export interface Address {
  address: string;
  confirmed: boolean;
}

export interface Channel {
  id: string;
  kind: string;
  name: string;
  /** The kind's settings; its secrets shown masked (`…1234`). */
  config: Record<string, unknown>;
  quiet_hours: Record<string, unknown> | null;
  digest: Record<string, unknown> | null;
  state: "active" | "failing" | "disabled";
  failing_since: string | null;
  disabled_reason: string | null;
  updated_at: string;
  addresses: Address[];
}

/** A kind a team may add, with what its configuration holds. */
export interface Kind {
  kind: string;
  secret_fields: string[];
  config_schema: {
    properties?: Record<string, SchemaField>;
    required?: string[];
  };
}

export interface SchemaField {
  type?: string | string[];
  description?: string;
  enum?: string[];
  default?: unknown;
  title?: string;
}

export interface Rule {
  id: string;
  name: string;
  scope: {
    projects?: string[];
    environments?: string[];
    resources?: string[];
    labels?: Record<string, string>;
  };
  match: { categories?: string[]; events?: string[]; min_severity?: string };
  channel_ids: string[];
  delivery: "immediate" | "digest" | "both";
  repeat_interval_s: number | null;
  builtin: string | null;
  enabled: boolean;
  updated_at: string;
}

export interface CatalogueEntry {
  event_type: string;
  category: string;
  default_severity: string;
  default_on: boolean;
  title: string;
  resolved_by: string | null;
  fields: string[];
}

export interface Delivery {
  id: string;
  notice_id: string;
  event_type: string;
  title: string | null;
  channel_id: string;
  channel: string;
  kind: string;
  status: "pending" | "sent" | "failed" | "suppressed" | "grouped" | "held";
  suppressed_reason: string | null;
  attempts: number;
  last_status: number | null;
  last_error: string | null;
  latency_ms: number | null;
  created_at: string;
}

export interface TestAnswer {
  ok: boolean;
  status?: number | null;
  error?: string;
  latency_ms: number;
}

export const channelPath = (id: string) => `/v1/notifications/channels/${encodeURIComponent(id)}`;
export const rulePath = (id: string) => `/v1/notifications/rules/${encodeURIComponent(id)}`;

/** How a kind is named on the page. */
const KIND_NAMES: Record<string, string> = {
  in_app: "In-app",
  email: "Email",
  slack: "Slack",
  mattermost: "Mattermost",
  rocketchat: "Rocket.Chat",
  discord: "Discord",
  teams: "Microsoft Teams",
  googlechat: "Google Chat",
  lark: "Lark",
  zulip: "Zulip",
  matrix: "Matrix",
  telegram: "Telegram",
  ntfy: "ntfy",
  gotify: "Gotify",
  pushover: "Pushover",
  apprise: "Apprise",
  paging: "Paging service",
  webhook: "Webhook",
  fake: "Test channel",
};

export const kindName = (kind: string) => KIND_NAMES[kind] ?? kind;

/** Who a people channel (`in_app`, `email`) addresses. */
export interface Recipients {
  roles?: string[];
  permission?: string;
  actor?: boolean;
  members_with_access?: boolean;
}

/** A people channel's recipients in words. */
export function recipientsSummary(r: Recipients | undefined): string {
  if (!r) return "nobody yet";
  const parts: string[] = [];
  if (r.members_with_access) parts.push("members who may see the subject");
  if (r.roles?.length) parts.push(r.roles.map((role) => `${role}s`).join(" and "));
  if (r.permission) parts.push(`holders of ${r.permission}`);
  if (r.actor) parts.push("whoever did it");
  return parts.length ? parts.join(", ") : "nobody yet";
}

/** A rule's match in words. */
export function matchSummary(m: Rule["match"]): string {
  const what = [...(m.categories ?? []), ...(m.events ?? [])];
  const head = what.length ? what.join(", ") : "every notice";
  return m.min_severity ? `${head}, ${m.min_severity} and up` : head;
}

/** A rule's scope in words. */
export function scopeSummary(s: Rule["scope"]): string {
  const parts: string[] = [];
  if (s.projects?.length) parts.push(`projects ${s.projects.join(", ")}`);
  if (s.environments?.length) parts.push(`environments ${s.environments.join(", ")}`);
  if (s.resources?.length) parts.push(`resources ${s.resources.join(", ")}`);
  const labels = Object.entries(s.labels ?? {});
  if (labels.length) parts.push(labels.map(([k, v]) => `${k}=${v}`).join(", "));
  return parts.length ? parts.join("; ") : "everywhere";
}

/** A comma- or line-separated list, trimmed, without blanks. */
export function listOf(text: string): string[] {
  return text
    .split(/[\n,]/)
    .map((s) => s.trim())
    .filter(Boolean);
}

/** A delivery's state as a status tone (`StatusChip`). */
export function deliveryTone(
  status: Delivery["status"],
): "success" | "danger" | "warning" | "neutral" {
  switch (status) {
    case "sent":
      return "success";
    case "failed":
      return "danger";
    case "pending":
    case "held":
      return "warning";
    default:
      return "neutral";
  }
}

/** A replay is offered for what has an outcome. */
export const replayable = (d: Delivery) => ["sent", "failed", "suppressed"].includes(d.status);
