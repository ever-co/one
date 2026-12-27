import { api, me, problemMessage } from "@ever-one/plugin-sdk";
import { StatusChip, type StatusIcon, type StatusTone, toast } from "@ever-one/ui";

// ── the API's shapes (spec 033 decision 24) ─────────────────────────────────

/** What a preview made of one template resource. */
export interface Member {
  template: string;
  instance?: string;
  /** A template database's mode (decision 15). */
  database?: string;
}

/** A preview group, as `/v1/previews` shows it. */
export interface Preview {
  id: string;
  project_id: string;
  ref_key: string;
  origin: "pr" | "branch" | "manual";
  trust: "trusted" | "untrusted";
  status: string;
  head_sha?: string;
  image?: string;
  reason?: string;
  number?: number;
  approved_sha?: string;
  created_at: string;
  last_deployed_at?: string;
  expires_at: string;
  destroyed_at?: string;
  members: Member[];
}

/** A project's preview settings (spec 033 §3); the form edits a few, the rest go back as read. */
export interface Settings {
  template?: string | null;
  pull_requests: "off" | "on";
  untrusted: "off" | "approve" | "build-without-secrets";
  skip_drafts: boolean;
  access: "platform" | "basic" | "public";
  max_active: number;
  idle_ttl_days: number;
  max_age_days: number;
  sleep_after_hours?: number | null;
  size: { replicas: number; cpu_millis: number; memory_mib: number };
  [key: string]: unknown;
}

// ── URLs ────────────────────────────────────────────────────────────────────

export const previewsUrl = (project: string) =>
  `/v1/previews?project=${encodeURIComponent(project)}`;
export const previewUrl = (id: string) => `/v1/previews/${encodeURIComponent(id)}`;
export const settingsUrl = (project: string) =>
  `/v1/previews/settings?project=${encodeURIComponent(project)}`;
export const previewsHref = (slug: string) => `/projects/${encodeURIComponent(slug)}/previews`;
export const previewHref = (slug: string, id: string) =>
  `${previewsHref(slug)}/${encodeURIComponent(id)}`;

/** The workspace's preview topic (decision 24): a status change re-reads the page. */
export const topics = () => (me() ? [`previews:${me()?.workspace.id}`] : []);

export const PROJECT_NOT_FOUND = {
  title: "Project not found",
  description: "It may have been deleted, or it belongs to another team.",
};

// ── words ───────────────────────────────────────────────────────────────────

/** A ref key as people say it: `feature/x`, `tag v1.2`, `PR #42`, a short commit. */
export function refLabel(key: string): string {
  const [kind, ...rest] = key.split(":");
  const name = rest.join(":");
  switch (kind) {
    case "branch":
      return name;
    case "tag":
      return `tag ${name}`;
    case "pr":
      return `PR #${name}`;
    case "commit":
      return name.slice(0, 8);
    default:
      return key;
  }
}

/** A preview's states in the console's status vocabulary: "Deploying" is working, as a
 * resource's; asleep and removed take the resource's icons. */
const STATUS: Record<string, { label: string; tone: StatusTone; icon?: StatusIcon }> = {
  pending_approval: { label: "Waiting for approval", tone: "warning" },
  creating: { label: "Deploying", tone: "progress" },
  ready: { label: "Ready", tone: "success" },
  failed: { label: "Failed", tone: "danger" },
  limited: { label: "Waiting for a slot", tone: "warning" },
  sleeping: { label: "Sleeping", tone: "neutral", icon: "asleep" },
  destroying: { label: "Being removed", tone: "neutral", icon: "spinner" },
  destroyed: { label: "Removed", tone: "neutral", icon: "canceled" },
};

/** A preview's status in words, with its tone. */
export function StatusBadge(props: { status: string }) {
  const s = () => STATUS[props.status] ?? { label: props.status, tone: "neutral" as StatusTone };
  return <StatusChip tone={s().tone} label={s().label} icon={s().icon} />;
}

/** A trust level in words (decision 9): an untrusted head builds without secrets. */
export function TrustBadge(props: { trust: string }) {
  return (
    <StatusChip
      tone={props.trust === "trusted" ? "neutral" : "warning"}
      label={props.trust === "trusted" ? "Trusted" : "Untrusted"}
    />
  );
}

/** The live statuses a person acts on. */
export const canWake = (p: Preview) => p.status === "sleeping";
export const canExtend = (p: Preview) => !["destroying", "destroyed"].includes(p.status);
export const canDestroy = canExtend;
export const canApprove = (p: Preview) => p.status === "pending_approval" && Boolean(p.head_sha);

/** Runs one action on a preview and says how it went. */
export async function act(
  preview: Preview,
  action: "wake" | "extend" | "destroy" | "approve",
  done: () => void,
): Promise<void> {
  const labels = {
    wake: ["Waking the preview", "Could not wake the preview"],
    extend: ["Kept 30 more days", "Could not extend the preview"],
    destroy: ["Removing the preview", "Could not remove the preview"],
    approve: ["Approved: deploying that commit", "Could not approve"],
  } as const;
  try {
    await api.post(
      `${previewUrl(preview.id)}/${action}`,
      action === "approve" ? { head_sha: preview.head_sha } : undefined,
    );
    toast(labels[action][0], { tone: "success" });
    done();
  } catch (error) {
    toast(labels[action][1], { description: problemMessage(error), tone: "danger" });
  }
}
