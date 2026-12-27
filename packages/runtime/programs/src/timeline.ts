/**
 * The shapes the core program routes answer with (spec 023), and how a timeline folds into the
 * steps a person reads. Pure: no request, no DOM.
 */

/** A program as `/v1/programs/{id}` shows it (never its state). */
export interface ProgramView {
  id: string;
  kind: string;
  owner_plugin: string;
  subject: string | null;
  workspace_id: string | null;
  active_kind: string;
  label: string;
  status: "running" | "waiting" | "succeeded" | "failed" | "canceled";
  wait_reason: "poll" | "retry" | "children" | "human" | "window" | "queued" | null;
  ending: string | null;
  attempts: number;
  last_error: string | null;
  parent_id: string | null;
  outcome: unknown;
  next_run_at: string;
  deadline_at: string | null;
  hard_deadline_at: string | null;
  signals: string[];
  created_by: string | null;
  created_at: string;
  updated_at: string;
  ended_at: string | null;
}

/** One timeline row (`/v1/programs/{id}/events`). */
export interface ProgramEvent {
  seq: number;
  label: string;
  kind: string;
  status: string;
  attempt: number;
  message: string | null;
  started_at: string | null;
  at: string;
}

/** One step as the timeline shows it: a label's run, its tries and how it ended. */
export interface Step {
  label: string;
  /** When it began (its first try). */
  started: string;
  /** When the next step began, or the program ended; `null` while it runs or waits. */
  ended: string | null;
  /** Tries so far. */
  attempts: number;
  /** The last error or reason it reported. */
  error: string | null;
  /** Where it stands. */
  state: "done" | "active" | "failed" | "canceled";
  /** It ran past a deadline (`program.overdue`). */
  overdue: boolean;
}

/** Whether a status has ended. */
export function ended(status: ProgramView["status"]): boolean {
  return status === "succeeded" || status === "failed" || status === "canceled";
}

/** The rows that are markers on a step rather than a step's run. */
const MARKERS = new Set(["overdue", "recovered", "promoted"]);

/**
 * Folds a timeline (oldest first) into steps: consecutive rows of one label are one step (its
 * retries and waits); a label entered again after another is a new step. The last step is the
 * active one until the program ends.
 */
export function steps(events: ProgramEvent[], program?: Pick<ProgramView, "status">): Step[] {
  const out: Step[] = [];
  for (const event of events) {
    if (event.kind === "overdue") {
      const last = out.at(-1);
      if (last) last.overdue = true;
      continue;
    }
    if (MARKERS.has(event.kind)) continue;
    const last = out.at(-1);
    if (last && last.label === event.label) {
      last.attempts = Math.max(last.attempts, event.attempt);
      if (event.message) last.error = event.message;
      continue;
    }
    if (last && last.ended === null) last.ended = event.started_at ?? event.at;
    out.push({
      label: event.label,
      started: event.started_at ?? event.at,
      ended: null,
      attempts: Math.max(1, event.attempt),
      error: event.message,
      state: "done",
      overdue: false,
    });
  }
  for (const [i, step] of out.entries()) {
    const last = i === out.length - 1;
    if (!last) {
      step.state = "done";
      continue;
    }
    if (!program || !ended(program.status)) {
      step.state = "active";
    } else {
      step.state =
        program.status === "failed"
          ? "failed"
          : program.status === "canceled"
            ? "canceled"
            : "done";
    }
  }
  return out;
}

/** The live topic a workspace's programs change on. */
export function topicFor(workspaceId: string): string {
  return `programs:${workspaceId}`;
}

/** A person-readable line for why a program waits. */
export function waiting(program: Pick<ProgramView, "status" | "wait_reason">): string | null {
  if (program.status !== "waiting") return null;
  switch (program.wait_reason) {
    case "human":
      return "Waiting for a person";
    case "children":
      return "Waiting for its parts to finish";
    case "window":
      return "Waiting for its maintenance window";
    case "retry":
      return "Retrying after an error";
    case "queued":
      return "Queued behind another operation";
    default:
      return "Waiting";
  }
}

// ── words for kinds, steps and subjects ────────────────────────────────────────────────────────

/** Kinds whose words are not their name's. Others read from the name itself (`kindLabel`). */
const KIND_WORDS: Record<string, string> = {
  "hello.wave": "Wave",
  "deployments.rollout": "Rollout",
  "sources.hook_install": "Install a Git webhook",
  "sources.hook_remove": "Remove a Git webhook",
};

/** `snake_case` or `kebab-case` as a sentence: `wait_healthy` → "Wait healthy". */
export function words(name: string): string {
  const text = name.replace(/[_-]+/g, " ").trim();
  return text ? text.charAt(0).toUpperCase() + text.slice(1) : name;
}

/**
 * A program's kind as people say it: `deployments.rollout` → "Rollout", an unknown kind from its
 * name after the plugin (`backups.verify_restore` → "Verify restore"). The plugin that owns it
 * is `kindOwner`.
 */
export function kindLabel(kind: string): string {
  if (Object.hasOwn(KIND_WORDS, kind)) return KIND_WORDS[kind] as string;
  const dot = kind.indexOf(".");
  return words(dot < 0 ? kind : kind.slice(dot + 1));
}

/** The plugin a program kind belongs to: `deployments.rollout` → "deployments". */
export function kindOwner(kind: string): string {
  const dot = kind.indexOf(".");
  return dot < 0 ? "" : kind.slice(0, dot);
}

/**
 * Where a program's subject lives in the console, when it is something with a page: a resource
 * (`res_…`) opens its permalink, another program its operation. Other subjects have no page yet.
 */
export function subjectHref(subject: string | null): string | null {
  if (!subject) return null;
  if (/^res_[0-9A-Za-z]+$/.test(subject)) return `/r/${subject}`;
  if (/^prg_[0-9A-Za-z]+$/.test(subject)) return `/operations/${subject}`;
  return null;
}

/** The status filters of the operations list, as the API takes them (`status=`). */
export const STATUS_FILTERS = [
  { value: "", label: "All" },
  { value: "active", label: "Running or waiting" },
  { value: "running", label: "Running" },
  { value: "waiting", label: "Waiting" },
  { value: "succeeded", label: "Succeeded" },
  { value: "failed", label: "Failed" },
  { value: "canceled", label: "Canceled" },
] as const;

/**
 * The programs that ended between two snapshots of the active list: in `before`, not in `after`.
 * The activity centre tells the person when work they started ends.
 */
export function endedSince(before: ProgramView[], after: ProgramView[]): ProgramView[] {
  const still = new Set(after.map((p) => p.id));
  return before.filter((p) => !still.has(p.id));
}

/**
 * Whether a person can resume the program now: it waits for a person or for its window, and it
 * accepts `wake`. (A program waiting on a retry, its parts or the queue resumes by itself.)
 */
export function wakeable(
  program: Pick<ProgramView, "status" | "wait_reason" | "signals">,
): boolean {
  return (
    program.status === "waiting" &&
    (program.wait_reason === "human" || program.wait_reason === "window") &&
    program.signals.includes("wake")
  );
}
