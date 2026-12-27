import type { ConfigWrite } from "@ever-one/plugin-sdk";
import { api, gitNote, me, problemMessage, refusalCode } from "@ever-one/plugin-sdk";
import { Badge, type BadgeTone, toast } from "@ever-one/ui";

// ── API shapes ──────────────────────────────────────────────────────────────

export type Status = "pending" | "verifying" | "verified" | "failed";
export type Method = "dns-txt" | "dns-cname";

export interface Domain {
  id: string;
  name: string;
  status: Status;
  challenge: { method: Method; record_name: string; record_value: string };
  verified_at: string | null;
  last_checked_at: string | null;
  created_at: string;
  attached: { project_id: string; committed: boolean }[];
  /** Its hosts answer `Strict-Transport-Security` (spec H06). */
  hsts?: boolean;
  /** Its `www`/apex setting: `none`, `to-www` or `to-apex`. */
  redirect?: string;
}

export interface Mirrored {
  project: string;
  git: ConfigWrite;
}

export interface ProjectSummary {
  id: string;
  slug: string;
  name: string;
  status: string;
}

// ── helpers ─────────────────────────────────────────────────────────────────

export const topics = () => (me() ? [`domains:${me()?.workspace.id}`] : []);
export const projectTopics = () => (me() ? [`projects:${me()?.workspace.id}`] : []);

const STATUS: Record<Status, { label: string; tone: BadgeTone }> = {
  pending: { label: "Waiting for DNS", tone: "neutral" },
  verifying: { label: "Verifying", tone: "info" },
  verified: { label: "Verified", tone: "success" },
  failed: { label: "Not verified", tone: "danger" },
};

export function StatusBadge(props: { status: Status }) {
  const s = () => STATUS[props.status] ?? STATUS.pending;
  return <Badge tone={s().tone}>{s().label}</Badge>;
}

export const PROJECT_NOT_FOUND = {
  title: "Project not found",
  description: "It may have been deleted, or it belongs to another team.",
};

export const path = (name: string, suffix = "") =>
  `/v1/domains/${encodeURIComponent(name)}${suffix}`;

function mirroredNote(mirrored: Mirrored[]): string | undefined {
  const notes = mirrored.map((m) => `${m.project}: ${gitNote(m.git)}`);
  return notes.length > 0 ? notes.join(" ") : undefined;
}

export async function attach(name: string, projects: string[]): Promise<boolean> {
  try {
    const result = await api.post<{ mirrored: Mirrored[] }>(path(name, "/attach"), { projects });
    toast(`${name} attached`, { description: mirroredNote(result.mirrored), tone: "success" });
    return true;
  } catch (error) {
    toast(refusalCode(error) === "not-verified" ? "Verify the domain first" : "Could not attach", {
      description: problemMessage(error),
      tone: "danger",
    });
    return false;
  }
}

export async function detach(name: string, project: string): Promise<boolean> {
  try {
    const result = await api.post<{ mirrored: Mirrored[] }>(path(name, "/detach"), {
      projects: [project],
    });
    toast(`${name} detached from ${project}`, { description: mirroredNote(result.mirrored) });
    return true;
  } catch (error) {
    toast("Could not detach", { description: problemMessage(error), tone: "danger" });
    return false;
  }
}
