// Pure counting for the overview cards and the environment cards (spec 046), tested with
// `node --test`. No imports.

/** The phases a summary groups by, in the order it shows them. */
export const PHASE_GROUPS = [
  { id: "running", label: "running", phases: ["running"] },
  { id: "working", label: "deploying or pending", phases: ["deploying", "pending", "deleting"] },
  { id: "attention", label: "failed or degraded", phases: ["failed", "degraded"] },
  { id: "waiting", label: "waiting for a target", phases: ["pending-target"] },
  { id: "resting", label: "stopped, asleep or paused", phases: ["stopped", "asleep", "paused"] },
] as const;

export type PhaseGroup = (typeof PHASE_GROUPS)[number]["id"];

interface Countable {
  environment: string;
  status: { phase: string };
}

/** How many resources fall in each phase group (a phase it does not know counts as working). */
export function countByGroup(resources: Countable[]): Record<PhaseGroup, number> {
  const out = { running: 0, working: 0, attention: 0, waiting: 0, resting: 0 } as Record<
    PhaseGroup,
    number
  >;
  for (const r of resources) {
    const group = PHASE_GROUPS.find((g) =>
      (g.phases as readonly string[]).includes(r.status.phase),
    );
    out[group?.id ?? "working"] += 1;
  }
  return out;
}

/** The resources of each environment, by name of the environment. */
export function byEnvironment<T extends Countable>(resources: T[]): Map<string, T[]> {
  const out = new Map<string, T[]>();
  for (const r of resources) out.set(r.environment, [...(out.get(r.environment) ?? []), r]);
  return out;
}

interface Comparable extends Countable {
  name: string;
  kind: string;
  spec: Record<string, unknown>;
}

/** One line of an environment comparison: a resource name and how the two environments differ. */
export interface Difference {
  name: string;
  kind: string;
  /** `left` / `right`: present only there. `differs`: in both, with `changes`. `same`. */
  state: "left" | "right" | "differs" | "same";
  changes: string[];
}

/** The image a resource runs: its spec's own, or its first process's. */
function image(spec: Record<string, unknown>): string | undefined {
  if (typeof spec.image === "string") return spec.image;
  const first = Array.isArray(spec.processes) ? spec.processes[0] : undefined;
  return first &&
    typeof first === "object" &&
    typeof (first as { image?: unknown }).image === "string"
    ? (first as { image: string }).image
    : undefined;
}

/** The replicas its first process asks for (the default is 1). */
function replicas(spec: Record<string, unknown>): number {
  const first = Array.isArray(spec.processes) ? spec.processes[0] : undefined;
  const value =
    first && typeof first === "object" ? (first as { replicas?: unknown }).replicas : undefined;
  return typeof value === "number" ? value : 1;
}

/**
 * Two environments side by side (spec 046 decision 8): which resources one has and the other does
 * not, and, for those in both, whether the image, the replicas or the rest of the spec differ.
 */
export function compareEnvironments(left: Comparable[], right: Comparable[]): Difference[] {
  const key = (r: Comparable) => `${r.kind}/${r.name}`;
  const l = new Map(left.map((r) => [key(r), r]));
  const r = new Map(right.map((x) => [key(x), x]));
  const out: Difference[] = [];
  for (const k of [...new Set([...l.keys(), ...r.keys()])].sort()) {
    const a = l.get(k);
    const b = r.get(k);
    const any = (a ?? b) as Comparable;
    if (!b) out.push({ name: any.name, kind: any.kind, state: "left", changes: [] });
    else if (!a) out.push({ name: any.name, kind: any.kind, state: "right", changes: [] });
    else {
      const changes: string[] = [];
      if (image(a.spec) !== image(b.spec)) {
        changes.push(`image ${image(a.spec) ?? "none"} → ${image(b.spec) ?? "none"}`);
      }
      if (replicas(a.spec) !== replicas(b.spec)) {
        changes.push(`replicas ${replicas(a.spec)} → ${replicas(b.spec)}`);
      }
      if (changes.length === 0 && JSON.stringify(a.spec) !== JSON.stringify(b.spec)) {
        changes.push("other settings");
      }
      out.push({
        name: any.name,
        kind: any.kind,
        state: changes.length > 0 ? "differs" : "same",
        changes,
      });
    }
  }
  return out;
}
