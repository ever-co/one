/**
 * The Targets page's pure rules (spec 024 / H03): the API shapes of targets and placement
 * policies, how a target's health and capabilities read, and the policy form. No Solid, no DOM:
 * `node --test` runs `targets.test.mjs` against this file as it is.
 */

export type Tone = "neutral" | "primary" | "success" | "warning" | "danger" | "info";

/** What a target can do (`GET /v1/compute/targets/<id>/capabilities`); a key not sent is absent. */
export interface Capabilities {
  arch?: string[];
  protocols?: { tcp?: boolean; udp?: boolean; http?: boolean };
  public_ingress?: boolean;
  volumes?: "none" | "local" | "network" | string;
  gpu?: boolean;
  privileged_allowed?: boolean;
  max_replicas?: number | null;
  exec?: boolean;
  logs?: boolean;
  metrics?: boolean;
  jobs?: boolean;
  sandboxed_runtime?: boolean;
  kubernetes_version?: string | null;
  regions?: string[];
}

/** One target, as `GET /v1/compute/targets` lists it. */
export interface Target {
  id: string;
  /** `workspace`: the team's own. `platform`: offered to the team. */
  scope: "workspace" | "platform" | string;
  kind: string;
  name: string;
  labels: Record<string, string>;
  health: "healthy" | "degraded" | "unreachable" | "unknown" | string;
  health_at: string | null;
  capabilities: Capabilities;
  capacity: Record<string, unknown>;
  created_at: string | null;
  /** The server a `node` target is (spec 025 decision 5). */
  server?: string | null;
  /** The kind's own settings; never sent for an offered target. */
  config?: Record<string, unknown>;
  /** How a platform target is offered to this team. */
  offer?: { isolation_level?: string; dedicated?: boolean } | null;
}

/** One version of a workspace's placement policy; a rule that is `null` is not applied. */
export interface Policy {
  version: number;
  allowed_target_kinds: string[] | null;
  allowed_regions: string[] | null;
  min_isolation: string | null;
  max_hourly_cost_micro_usd: number | null;
  created_by?: string | null;
  created_at?: string | null;
}

/** `GET /v1/compute/placement-policies`. */
export interface PolicyView {
  policy: Policy | null;
  versions: Policy[];
}

// ── how things read ─────────────────────────────────────────────────────────

const KINDS: Record<string, string> = {
  node: "Server",
  "node-pool": "Server pool",
  kubernetes: "Kubernetes cluster",
  gitops: "GitOps repository",
  "zero-runtime": "Zero runtime",
  "vm-host": "VM host",
  fake: "Test target",
};

/** A target kind in words (an unknown one reads as itself). */
export function kindLabel(kind: string): string {
  return Object.hasOwn(KINDS, kind) ? (KINDS[kind] as string) : kind;
}

const HEALTH: Record<string, { label: string; tone: Tone }> = {
  healthy: { label: "Healthy", tone: "success" },
  degraded: { label: "Degraded", tone: "warning" },
  unreachable: { label: "Unreachable", tone: "danger" },
  unknown: { label: "No report yet", tone: "neutral" },
};

/** A health's label and tone (an unknown one reads as "no report yet"). */
export function healthView(health: string): { label: string; tone: Tone } {
  return Object.hasOwn(HEALTH, health)
    ? (HEALTH[health] as { label: string; tone: Tone })
    : (HEALTH.unknown as { label: string; tone: Tone });
}

/** Where a target is, in a few words: its regions and architectures. */
export function where(target: Target): string {
  const parts = [...(target.capabilities.regions ?? []), ...(target.capabilities.arch ?? [])];
  return parts.length > 0 ? parts.join(" · ") : "-";
}

/** A target's capabilities as lines for a person: what it can do, then what it cannot. */
export function capabilityLines(c: Capabilities): { label: string; value: string }[] {
  const yes = (flag: boolean | undefined) => (flag ? "Yes" : "No");
  const protocols = [
    c.protocols?.tcp ? "TCP" : null,
    c.protocols?.udp ? "UDP" : null,
    c.protocols?.http ? "HTTP" : null,
  ].filter((p): p is string => p !== null);
  const lines = [
    { label: "Architectures", value: (c.arch ?? []).join(", ") || "Not reported" },
    { label: "Regions", value: (c.regions ?? []).join(", ") || "Not reported" },
    { label: "Protocols", value: protocols.join(", ") || "None" },
    { label: "Public ingress", value: yes(c.public_ingress) },
    {
      label: "Volumes",
      value: c.volumes === "network" ? "Network" : c.volumes === "local" ? "Local" : "None",
    },
    {
      label: "Replicas per process",
      value: typeof c.max_replicas === "number" ? `Up to ${c.max_replicas}` : "No stated limit",
    },
    { label: "Logs", value: yes(c.logs) },
    { label: "Exec", value: yes(c.exec) },
    { label: "Metrics", value: yes(c.metrics) },
    { label: "Jobs", value: yes(c.jobs) },
    { label: "GPU", value: yes(c.gpu) },
  ];
  if (c.kubernetes_version) lines.push({ label: "Kubernetes", value: c.kubernetes_version });
  return lines;
}

/** Labels as `key=value`, the person's first and the platform's (`ever.*`) last. */
export function labelList(labels: Record<string, string>): string[] {
  return Object.entries(labels)
    .sort(
      ([a], [b]) =>
        Number(a.startsWith("ever.")) - Number(b.startsWith("ever.")) || a.localeCompare(b),
    )
    .map(([k, v]) => (v ? `${k}=${v}` : k));
}

// ── the placement policy ────────────────────────────────────────────────────

export const ISOLATION_LEVELS = ["trusted", "hardened", "sandboxed", "vm"] as const;

const ISOLATION: Record<string, string> = {
  trusted: "Trusted (shared kernel)",
  hardened: "Hardened",
  sandboxed: "Sandboxed runtime",
  vm: "Its own virtual machine",
};

export function isolationLabel(level: string): string {
  return Object.hasOwn(ISOLATION, level) ? (ISOLATION[level] as string) : level;
}

/** Micro-dollars per hour as dollars (`1500000` reads `$1.50`). */
export function hourly(microUsd: number): string {
  const dollars = microUsd / 1_000_000;
  // Under a dollar two significant digits say more than two decimals (`$0.0015`).
  return `$${dollars >= 1 || dollars === 0 ? dollars.toFixed(2) : dollars.toPrecision(2)}`;
}

/** A policy's rules in words; a policy without rules (or none at all) allows everything. */
export function policyLines(policy: Policy | null): string[] {
  if (!policy) return [];
  const lines: string[] = [];
  if (policy.allowed_target_kinds) {
    lines.push(`Only these kinds: ${policy.allowed_target_kinds.map(kindLabel).join(", ")}`);
  }
  if (policy.allowed_regions) {
    lines.push(`Only these regions: ${policy.allowed_regions.join(", ")}`);
  }
  if (policy.min_isolation) {
    lines.push(`Shared targets need at least: ${isolationLabel(policy.min_isolation)}`);
  }
  if (typeof policy.max_hourly_cost_micro_usd === "number") {
    lines.push(`At most ${hourly(policy.max_hourly_cost_micro_usd)} per hour`);
  }
  return lines;
}

/** The policy form as typed. */
export interface PolicyForm {
  kinds: string[];
  /** Regions separated by commas. */
  regions: string;
  minIsolation: string;
  /** Dollars per hour, as typed. */
  maxHourly: string;
}

export function formOf(policy: Policy | null): PolicyForm {
  return {
    kinds: policy?.allowed_target_kinds ?? [],
    regions: (policy?.allowed_regions ?? []).join(", "),
    minIsolation: policy?.min_isolation ?? "",
    maxHourly:
      typeof policy?.max_hourly_cost_micro_usd === "number"
        ? String(policy.max_hourly_cost_micro_usd / 1_000_000)
        : "",
  };
}

/** The body of `POST /v1/compute/placement-policies` for the form, or what is wrong with it. */
export function policyBody(
  form: PolicyForm,
): { body: Record<string, unknown> } | { error: string } {
  const regions = form.regions
    .split(",")
    .map((r) => r.trim())
    .filter(Boolean);
  if (regions.some((r) => r.length > 63)) return { error: "A region is at most 63 characters." };
  const body: Record<string, unknown> = {};
  if (form.kinds.length > 0) body.allowed_target_kinds = form.kinds;
  if (regions.length > 0) body.allowed_regions = regions;
  if (form.minIsolation) body.min_isolation = form.minIsolation;
  const typed = form.maxHourly.trim();
  if (typed !== "") {
    const dollars = Number(typed);
    if (!Number.isFinite(dollars) || dollars < 0) {
      return { error: "The hourly limit is a number of dollars, 0 or more." };
    }
    body.max_hourly_cost_micro_usd = Math.round(dollars * 1_000_000);
  }
  return { body };
}
