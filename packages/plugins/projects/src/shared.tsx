import { ApiProblem, me } from "@ever-one/plugin-sdk";
import { Badge, type BadgeTone } from "@ever-one/ui";
import type { JSX } from "solid-js";

// ── API shapes ──────────────────────────────────────────────────────────────

export interface Project {
  id: string;
  slug: string;
  name: string;
  /** zero: an Ever Zero data repository. app: no repository; its resources name their sources. */
  kind?: "zero" | "app";
  provider: string;
  owner: string;
  repo: string;
  branch: string;
  status: "provisioning" | "active" | "dangling" | "archived";
  visibility: "public" | "private";
  deploy_target: string | null;
  renderer: string | null;
  seeded_from: string | null;
  registry_path: string;
  registry_committed: boolean;
  created_at: string;
  updated_at: string;
}

export interface RegistryInfo {
  provider: string;
  owner: string;
  repo: string;
  branch: string;
  last_synced_sha: string | null;
}

export interface Listing {
  projects: Project[];
  registry: RegistryInfo | null;
}

export interface Host {
  id: string;
  label: string;
  connected: boolean;
  /** A grant exists but the host no longer honours it: connect again (R20). */
  reconnect?: boolean;
  login: string | null;
  connect_url: string | null;
  install_url: string | null;
}

export interface Owner {
  login: string;
  kind: "user" | "organization";
}

export interface Watch {
  status: string;
  installation: string | null;
  watched_ref: string;
  last_rendered_sha: string | null;
}

export interface Detail extends Project {
  watch: Watch | null;
  html_url: string;
  /** In force, with where each came from (R45). */
  effective?: { renderer: Sourced; deployTarget: Sourced };
}

export interface RerenderEvent {
  sha: string;
  class: string;
  action: string;
  trigger: string;
  outcome: string;
  at: string;
}

// ── helpers ─────────────────────────────────────────────────────────────────

export const topics = () => (me() ? [`projects:${me()?.workspace.id}`] : []);

/** An app project has no repository: its resources name their own sources (spec 022). */
export function isAppProject(project: Pick<Project, "kind" | "seeded_from">): boolean {
  return project.kind === "app" || (project.kind === undefined && project.seeded_from === "app");
}

export function message(error: unknown): string {
  return error instanceof ApiProblem ? error.detail || error.message : String(error);
}

const STATUS: Record<Project["status"], { label: string; tone: BadgeTone }> = {
  provisioning: { label: "Provisioning", tone: "info" },
  active: { label: "Active", tone: "success" },
  dangling: { label: "Unreachable", tone: "danger" },
  archived: { label: "Archived", tone: "neutral" },
};

export function StatusBadge(props: { status: Project["status"] }) {
  const s = () => STATUS[props.status] ?? STATUS.active;
  return <Badge tone={s().tone}>{s().label}</Badge>;
}

export function shortSha(sha: string | null | undefined): string {
  return sha ? sha.slice(0, 7) : "—";
}

export function connectHref(host: Host, back: string): string | null {
  return host.connect_url ? `${host.connect_url}?redirect=${encodeURIComponent(back)}` : null;
}

export function Row(props: { label: string; children: JSX.Element }) {
  return (
    <div class="flex items-center justify-between gap-4 border-b border-border py-2 text-sm last:border-0">
      <span class="text-muted-foreground">{props.label}</span>
      <span class="min-w-0 truncate text-right font-medium">{props.children}</span>
    </div>
  );
}

/** A team's defaults (R45): tokens only; unset fields fall through to the built-ins. */
export interface Defaults {
  renderer?: string | null;
  deployTarget?: string | null;
  visibility?: "public" | "private" | null;
}

export interface DefaultsView {
  defaults: Defaults;
  builtIn: { renderer: string; deployTarget: string; visibility: string };
}

/** An effective value and where it came from (project → workspace → built-in). */
export interface Sourced {
  value: string;
  source: "project" | "workspace" | "built-in";
}

export function sourceLabel(source: Sourced["source"]): string {
  return source === "project"
    ? "set on this project"
    : source === "workspace"
      ? "team default"
      : "built-in";
}
