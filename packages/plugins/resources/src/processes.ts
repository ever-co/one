// The resource page's process list (spec 026 / H05): what `GET /v1/resources/:id/processes`
// answers, as the Processes tab shows it. Pure, so `node --test` covers it.

export type ProcessState =
  | "pending"
  | "starting"
  | "running"
  | "not-ready"
  | "degraded"
  | "stopped"
  | "unknown"
  | "absent";

export interface ProcessCondition {
  kind: string;
  status: boolean;
  reason?: string | null;
  message?: string | null;
}

export interface ProcessRow {
  name: string;
  image: string | null;
  /** The current release names it (false: the target still runs it, the release dropped it). */
  declared: boolean;
  replicas: { desired: number; ready: number };
  /** Replicas of the definition being replaced, while they still run. */
  replacing: { ready: number } | null;
  restarts: number;
  last_exit: { code: number; reason?: string | null } | null;
  state: ProcessState;
  conditions: ProcessCondition[];
  limits: { cpu_millis: number; memory_mib: number } | null;
}

export interface Processes {
  resource: string;
  target: { id: string; name: string; kind: string } | null;
  release: string | null;
  processes: ProcessRow[];
}

export type Tone = "success" | "warning" | "danger" | "neutral" | "progress";

const states: Record<ProcessState, { label: string; tone: Tone }> = {
  pending: { label: "Pending", tone: "neutral" },
  starting: { label: "Starting", tone: "progress" },
  running: { label: "Running", tone: "success" },
  "not-ready": { label: "Not ready", tone: "warning" },
  degraded: { label: "Crash looping", tone: "danger" },
  stopped: { label: "Stopped", tone: "neutral" },
  unknown: { label: "Unknown", tone: "neutral" },
  absent: { label: "Not running", tone: "warning" },
};

/** A state as a chip says it (a state a newer server sends reads as unknown). */
export function stateView(state: string): { label: string; tone: Tone } {
  return states[state as ProcessState] ?? states.unknown;
}

/** `1 / 2 ready`, with the replicas still being replaced. */
export function replicasText(row: Pick<ProcessRow, "replicas" | "replacing">): string {
  const base = `${row.replicas.ready} / ${row.replicas.desired} ready`;
  return row.replacing && row.replacing.ready > 0
    ? `${base} (${row.replacing.ready} of the previous definition)`
    : base;
}

/** How the process last ended: `exit 137 (oom-killed)`, or nothing. */
export function lastExitText(exit: ProcessRow["last_exit"]): string | null {
  if (!exit) return null;
  return exit.reason ? `exit ${exit.code} (${exit.reason})` : `exit ${exit.code}`;
}

/** `0.5 CPU · 256 MiB`; a limit of 0 is the target's default. */
export function limitsText(limits: ProcessRow["limits"]): string {
  if (!limits) return "—";
  const cpu =
    limits.cpu_millis > 0 ? `${Number((limits.cpu_millis / 1000).toFixed(3))} CPU` : "CPU: default";
  const memory = limits.memory_mib > 0 ? `${limits.memory_mib} MiB` : "memory: default";
  return `${cpu} · ${memory}`;
}

/** The health the target states: its failing conditions first, else `Healthy` when ready. */
export function healthText(row: Pick<ProcessRow, "conditions" | "replicas" | "state">): string {
  const failing = row.conditions.filter((c) => !c.status);
  if (failing.length > 0) {
    return failing.map((c) => (c.reason ? `${c.kind}: ${c.reason}` : c.kind)).join(", ");
  }
  if (row.state === "running" && row.replicas.ready >= row.replicas.desired) return "Healthy";
  return "—";
}
