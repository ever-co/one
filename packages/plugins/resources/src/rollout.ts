/**
 * Placing, planning and rolling out a resource (spec 024 / H03): the API shapes and how a plan
 * and a rollout read. No Solid, no DOM: `node --test` runs `rollout.test.mjs` against this file.
 */

export type Tone = "neutral" | "primary" | "success" | "warning" | "danger" | "info";

/** A target as the placement picker needs it (`GET /v1/compute/targets`). */
export interface TargetOption {
  id: string;
  scope: "workspace" | "platform" | string;
  kind: string;
  name: string;
  health: string;
  capabilities: { arch?: string[]; regions?: string[] };
}

export type PlanAction = "create" | "update-in-place" | "replace" | "delete" | "noop";

/** One line of a rollout plan: a process, a route or a volume. */
export interface Change {
  name: string;
  action: PlanAction | string;
  reasons?: string[];
}

/** `POST /v1/resources/<id>/plan`: what a rollout would change. Nothing is changed by asking. */
export interface RolloutPlan {
  resource: string;
  target: { id: string; name: string; kind: string };
  /** The existing release the plan is for; `null` for the spec as it stands. */
  release: string | null;
  current_release: string | null;
  summary: string;
  noop: boolean;
  disruptive: boolean;
  plan: {
    processes: Change[];
    routes?: Change[];
    volumes?: Change[];
    warnings?: string[];
  };
}

/** `POST /v1/deployments/rollouts` (202). */
export interface StartedRollout {
  deployment: { id: string; status: string; target: string; releaseId?: string };
  program: string;
  queued: boolean;
}

// ── the picker ──────────────────────────────────────────────────────────────

const KINDS: Record<string, string> = {
  node: "Server",
  "node-pool": "Server pool",
  kubernetes: "Kubernetes cluster",
  gitops: "GitOps repository",
  "zero-runtime": "Zero runtime",
  "vm-host": "VM host",
  fake: "Test target",
};

/** One target as a picker entry: its name, what it is, and a warning when it is not healthy. */
export function targetText(target: TargetOption): string {
  const kind = Object.hasOwn(KINDS, target.kind) ? KINDS[target.kind] : target.kind;
  const region = (target.capabilities.regions ?? [])[0];
  const health =
    target.health === "unreachable"
      ? " · unreachable"
      : target.health === "degraded"
        ? " · degraded"
        : "";
  return `${target.name} (${[kind, region].filter(Boolean).join(", ")})${health}`;
}

/** The picker's groups: the team's own targets, then those offered to it; each by name. */
export function partitionTargets(targets: readonly TargetOption[]): {
  own: TargetOption[];
  offered: TargetOption[];
} {
  const byName = (a: TargetOption, b: TargetOption) => a.name.localeCompare(b.name);
  return {
    own: targets.filter((t) => t.scope === "workspace").sort(byName),
    offered: targets.filter((t) => t.scope !== "workspace").sort(byName),
  };
}

/** A placed resource's target in words: its name when the team can see it, else its id. */
export function placedOn(
  placement: { target: string } | null,
  targets: readonly TargetOption[],
): string | null {
  if (!placement) return null;
  return targets.find((t) => t.id === placement.target)?.name ?? placement.target;
}

/** The body of `POST /v1/resources/<id>/move` for the picker's choice. */
export function placementBody(
  target: string,
  arch: string,
): { placement: { target: string; constraints?: { arch: string } } | null } {
  if (!target) return { placement: null };
  return {
    placement: arch ? { target, constraints: { arch } } : { target },
  };
}

// ── the plan ────────────────────────────────────────────────────────────────

const MARK: Record<string, string> = {
  create: "+",
  "update-in-place": "~",
  replace: "±",
  delete: "-",
  noop: "=",
};

const VERB: Record<string, string> = {
  create: "create",
  "update-in-place": "update in place",
  replace: "replace",
  delete: "delete",
  noop: "unchanged",
};

/** A plan as lines, one per process, route and volume: a mark, what it is, and why. */
export function rolloutPlanLines(plan: RolloutPlan["plan"]): string[] {
  const lines: string[] = [];
  const add = (what: string, changes: Change[] | undefined) => {
    for (const c of changes ?? []) {
      const why = c.reasons && c.reasons.length > 0 ? `: ${c.reasons.join("; ")}` : "";
      lines.push(
        `${MARK[c.action] ?? "?"} ${what} ${c.name} (${VERB[c.action] ?? c.action})${why}`,
      );
    }
  };
  add("process", plan.processes);
  add("route", plan.routes);
  add("volume", plan.volumes);
  return lines;
}

/** What the plan dialog says above the lines. */
export function planHeadline(plan: RolloutPlan): {
  text: string;
  tone: "success" | "warning" | "info";
} {
  if (plan.noop) {
    return { text: `${plan.target.name} already runs exactly this.`, tone: "success" };
  }
  if (plan.disruptive) {
    return {
      text: `Rolling out to ${plan.target.name} restarts or removes something that runs now.`,
      tone: "warning",
    };
  }
  return { text: `Rolling out to ${plan.target.name} changes:`, tone: "info" };
}

/** What a started rollout's toast says. */
export function startedNote(started: StartedRollout): string {
  return started.queued
    ? "Another rollout of this resource is still running; this one starts when it ends."
    : "The release is being applied. The resource turns Running once it is ready.";
}

/** The resource's `Rollout` condition in words, when the last rollout did not go live. */
export function rolloutNote(
  conditions: { type: string; status: string; reason?: string; message?: string }[] | undefined,
): { text: string; tone: Tone } | null {
  const c = (conditions ?? []).find((x) => x.type === "Rollout");
  if (c?.status !== "false") return null;
  if (c.reason === "Canceled") {
    return { text: "The last rollout was canceled.", tone: "neutral" };
  }
  return { text: `The last rollout failed: ${c.message ?? "no reason given"}`, tone: "danger" };
}
