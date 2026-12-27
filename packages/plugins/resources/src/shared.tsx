import { api, type ConfigWrite, me } from "@ever-one/plugin-sdk";
import { Badge, Copyable, StatusChip } from "@ever-one/ui";
import Box from "lucide-solid/icons/box";
import Briefcase from "lucide-solid/icons/briefcase";
import Clock from "lucide-solid/icons/clock";
import Database from "lucide-solid/icons/database";
import Globe from "lucide-solid/icons/globe";
import HardDrive from "lucide-solid/icons/hard-drive";
import Monitor from "lucide-solid/icons/monitor";
import { createResource, type JSX, Show } from "solid-js";
import { inPlace, inPlaceWords } from "./model";

export {
  buildSpec,
  type CreateForm,
  createCommand,
  editableLabels,
  parseLabelLines,
  phaseHelp,
  resourceHref,
  validImage,
  validName,
} from "./form";
export { labelList, parseLabels, planLines } from "./model";

// ── API shapes (spec 022 / H01) ─────────────────────────────────────────────

export interface Environment {
  id: string;
  project_id: string;
  name: string;
  kind: "production" | "preview" | "development" | "custom";
  protected: boolean;
  default_placement: { target: string; pool?: string } | null;
  labels: Record<string, string>;
  /** `ever.yml` for a Zero project's custom environment (Git is canonical), else `platform`. */
  source: "platform" | "ever.yml";
  created_at: string;
  updated_at: string;
  /** What happened to `ever.yml`, on a create or delete. */
  git?: ConfigWrite;
}

export type Phase =
  | "pending-target"
  | "pending"
  | "deploying"
  | "running"
  | "degraded"
  | "failed"
  | "stopped"
  | "asleep"
  | "paused"
  | "deleting";

export interface Resource {
  id: string;
  project_id: string;
  environment_id: string;
  environment: string;
  kind: string;
  name: string;
  spec: Record<string, unknown>;
  spec_version: number;
  placement: { target: string; pool?: string } | null;
  status: {
    phase: Phase;
    /** `status` is `true`, `false` or `unknown`. */
    conditions?: { type: string; status: string; reason?: string; message?: string }[];
  };
  generation: number;
  observed_generation: number;
  converging: boolean;
  labels: Record<string, string>;
  prevent_destroy: boolean;
  created_at: string;
  updated_at: string;
  deleted_at?: string;
  purge_after?: string;
  current_release_id?: string;
}

export interface Kind {
  id: string;
  data_bearing: boolean;
  /** Its owner plugin is not built yet: the definition is stored, nothing provisions it. */
  provisional: boolean;
  /**
   * It stands for something that runs outside Ever One's deploys (an adopted thing): it is never
   * placed and has no releases; its owner plugin makes and removes it.
   */
  managed_elsewhere?: boolean;
}

/** An immutable record of what a resource ran (`GET /v1/resources/{id}/releases`). */
export interface Release {
  id: string;
  resource_id: string;
  environment_id: string;
  workload: unknown;
  workload_hash: string;
  config_hash: string;
  source: unknown;
  reason: string | null;
  created_by: string | null;
  created_at: string;
  current: boolean;
}

/** One line of an import plan (the same diff `ever-one resources import --plan` prints). */
export interface PlanStep {
  environment: string;
  kind: string;
  name: string;
  action: "create" | "update" | "unchanged";
  changes?: string[];
  id?: string;
}

export interface Plan {
  format: string;
  manifest: string;
  environments: string[];
  resources: PlanStep[];
  missing: { id: string; environment: string; kind: string; name: string; deleted: boolean }[];
  applied: boolean;
  summary: { create: number; update: number; unchanged: number; missing: number };
  /** The format's report: what it read but did not map (`path: why`), for a Compose file. */
  notes?: string[];
}

// ── helpers ─────────────────────────────────────────────────────────────────

/** The workspace's resource-model topic: every change of an environment or a resource. */
export const topics = () => (me() ? [`resources:${me()?.workspace.id}`] : []);

export const PROJECT_NOT_FOUND = {
  title: "Project not found",
  description: "It may have been deleted, or it belongs to another team.",
};

export const q = encodeURIComponent;

export const environments = (project: string) =>
  api.get<Environment[]>(`/v1/resources/environments?project=${q(project)}`);

export const resources = (
  project: string,
  filter: { environment?: string; labels?: string; deleted?: boolean },
) => {
  const params = new URLSearchParams({ project });
  if (filter.environment) params.set("environment", filter.environment);
  if (filter.labels) params.set("labels", filter.labels);
  // Deleted resources in their grace period instead of the live ones.
  if (filter.deleted) params.set("deleted", "true");
  return api.get<Resource[]>(`/v1/resources?${params.toString()}`);
};

/** The kinds this installation can hold (`app`, `database`, …). */
export const kinds = () => api.get<Kind[]>("/v1/resources/kinds");

let kindsOnce: Promise<Kind[] | null> | null = null;

/**
 * The kinds, read once per page load (they change only with the build); `null` when they cannot
 * be read (not "no kinds": a page then offers nothing that depends on a kind), and asked again
 * next time.
 */
export function knownKinds(): Promise<Kind[] | null> {
  kindsOnce ??= kinds().catch(() => {
    kindsOnce = null;
    return null;
  });
  return kindsOnce;
}

/** Forgets the kinds read so far (tests that change them). */
export function forgetKinds(): void {
  kindsOnce = null;
}

/**
 * A resource's state as a chip: its phase, or, for a resource managed elsewhere (an adopted
 * thing), where it runs ("Runs on box-1, managed in place") instead of a phase it never has.
 */
export function StateChip(props: { resource: Resource }) {
  const [kindList] = createResource(knownKinds);
  const where = () =>
    props.resource.deleted_at ? null : inPlace(props.resource, kindList() ?? []);
  return (
    <Show
      when={where()}
      fallback={
        <PhaseBadge phase={props.resource.deleted_at ? "deleted" : props.resource.status.phase} />
      }
    >
      {(w) => <StatusChip tone="neutral" icon="dot" label={inPlaceWords(w())} />}
    </Show>
  );
}

export const resource = (id: string) => api.get<Resource>(`/v1/resources/${q(id)}`);

export const releases = (id: string) => api.get<Release[]>(`/v1/resources/${q(id)}/releases`);

/** What a kind is called in a sentence and a menu. */
const KIND_NAMES: Record<string, string> = {
  app: "App",
  "zero-site": "Zero site",
  database: "Database",
  volume: "Volume",
  job: "Job",
  vm: "Virtual machine",
};

export function kindName(kind: string): string {
  return Object.hasOwn(KIND_NAMES, kind) ? (KIND_NAMES[kind] as string) : kind;
}

/**
 * Whether a target is catching up with the resource's newest change. A resource with no target
 * (or a deleted one) has nothing converging on it, whatever its generations say.
 */
export function isConverging(resource: Resource): boolean {
  return resource.converging && !resource.deleted_at && resource.status.phase !== "pending-target";
}

/** A resource's phase in the console's one status vocabulary. */
export function PhaseBadge(props: { phase: Phase | string }) {
  return <StatusChip domain="resource" state={props.phase} />;
}

const KIND_ICONS: Record<string, (props: { class?: string }) => JSX.Element> = {
  app: Box,
  "zero-site": Globe,
  database: Database,
  volume: HardDrive,
  job: Clock,
  vm: Monitor,
};

export function KindIcon(props: { kind: string; class?: string }) {
  const Icon = KIND_ICONS[props.kind] ?? Briefcase;
  return <Icon class={props.class ?? "h-4 w-4"} />;
}

/**
 * The header every resource page shows (spec 022 §4: exported for the kinds' own pages): name,
 * kind, environment, phase, and whether the target is still converging on the newest change.
 */
export function ResourceHeader(props: {
  resource: Resource;
  actions?: JSX.Element;
  /** On the resource's own page the name is the page's heading. */
  heading?: boolean;
}) {
  const r = () => props.resource;
  return (
    <div class="flex flex-wrap items-start justify-between gap-3">
      <div class="flex min-w-0 items-start gap-3">
        <div
          class="flex h-9 w-9 shrink-0 items-center justify-center rounded-lg border bg-surface-secondary text-muted-foreground"
          aria-hidden="true"
        >
          <KindIcon kind={r().kind} />
        </div>
        <div class="min-w-0">
          <div class="flex flex-wrap items-center gap-2">
            <Show when={props.heading} fallback={<p class="truncate font-medium">{r().name}</p>}>
              <h1 class="truncate text-2xl font-semibold tracking-tight">{r().name}</h1>
            </Show>
            <Badge tone="primary">{r().environment}</Badge>
            <Badge>{r().kind}</Badge>
            <StateChip resource={r()} />
            <Show when={isConverging(r())}>
              <StatusChip
                tone="progress"
                label="Converging"
                detail={`${r().observed_generation}/${r().generation}`}
              />
            </Show>
            <Show when={r().prevent_destroy}>
              <Badge tone="warning">Protected from deletion</Badge>
            </Show>
          </div>
          <Copyable class="mt-1" value={r().id} label="resource id" />
        </div>
      </div>
      <Show when={props.actions}>{props.actions}</Show>
    </div>
  );
}
