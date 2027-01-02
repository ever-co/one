/**
 * The console's one status vocabulary (spec 046 decision 20). Every state a page shows (a
 * resource's phase, a deployment, a build, a job's run, a long-running operation and its steps) maps
 * here to one of six tones and a plain label, so "running" never means green on one page and blue on the next.
 * Pure: no DOM, no JSX. `StatusChip` (`status.tsx`) draws it with an icon and the text.
 */

/** neutral: at rest · info: accepted, not started · progress: working · success · warning · danger. */
export type StatusTone = "neutral" | "info" | "progress" | "success" | "warning" | "danger";

/** What kind of thing the state belongs to. */
export type StatusDomain = "resource" | "deployment" | "build" | "run" | "program" | "step";

/** The icon a state shows; a tone has a default, a few states have their own. */
export type StatusIcon =
  | "dot"
  | "dashed"
  | "clock"
  | "spinner"
  | "check"
  | "warning"
  | "error"
  | "stopped"
  | "canceled"
  | "asleep"
  | "paused";

export interface StatusView {
  label: string;
  tone: StatusTone;
  icon: StatusIcon;
}

const TONE_ICON: Record<StatusTone, StatusIcon> = {
  neutral: "dot",
  info: "clock",
  progress: "spinner",
  success: "check",
  warning: "warning",
  danger: "error",
};

type Entry = { label: string; tone: StatusTone; icon?: StatusIcon };

const VOCABULARY: Record<StatusDomain, Record<string, Entry>> = {
  // A resource's phase (spec 022 decision 10).
  resource: {
    "pending-target": { label: "Waiting for a target", tone: "neutral", icon: "dashed" },
    pending: { label: "Pending", tone: "info" },
    deploying: { label: "Deploying", tone: "progress" },
    running: { label: "Running", tone: "success" },
    degraded: { label: "Degraded", tone: "warning" },
    failed: { label: "Failed", tone: "danger" },
    stopped: { label: "Stopped", tone: "neutral", icon: "stopped" },
    // Scaled to zero and woken by its next request (spec 059, H38): at rest, not broken.
    asleep: { label: "Asleep", tone: "neutral", icon: "asleep" },
    // Held by a person: no program or reconcile loop touches it.
    paused: { label: "Paused", tone: "warning", icon: "paused" },
    deleting: { label: "Deleting", tone: "warning", icon: "spinner" },
    deleted: { label: "Deleted", tone: "neutral", icon: "canceled" },
  },
  deployment: {
    queued: { label: "Queued", tone: "info" },
    building: { label: "Building", tone: "progress" },
    // A resource's pipeline (spec 031): its release, its commands, its rollout, a person's yes.
    releasing: { label: "Releasing", tone: "progress" },
    deploying: { label: "Deploying", tone: "progress" },
    waiting_approval: { label: "Waiting for approval", tone: "warning" },
    ready: { label: "Ready", tone: "success" },
    error: { label: "Failed", tone: "danger" },
    rejected: { label: "Rejected", tone: "danger" },
    rolled_back: { label: "Rolled back", tone: "warning" },
    canceled: { label: "Canceled", tone: "neutral", icon: "canceled" },
    superseded: { label: "Superseded", tone: "neutral", icon: "canceled" },
    skipped: { label: "Skipped", tone: "neutral" },
    unknown: { label: "Unknown", tone: "neutral" },
  },
  // A build or another task of the runner; an image build (spec 032) waits, runs, pushes and ends.
  build: {
    starting: { label: "Starting", tone: "info" },
    queued: { label: "Queued", tone: "info", icon: "clock" },
    running: { label: "Running", tone: "progress" },
    pushing: { label: "Pushing", tone: "progress" },
    done: { label: "Done", tone: "success" },
    succeeded: { label: "Succeeded", tone: "success" },
    failed: { label: "Failed", tone: "danger" },
    canceled: { label: "Canceled", tone: "neutral", icon: "canceled" },
    skipped: { label: "Skipped", tone: "neutral" },
  },
  // A run of a job, or of a command run once (spec 040).
  run: {
    pending: { label: "Pending", tone: "info" },
    running: { label: "Running", tone: "progress" },
    succeeded: { label: "Succeeded", tone: "success" },
    failed: { label: "Failed", tone: "danger" },
    timed_out: { label: "Timed out", tone: "danger", icon: "clock" },
    canceled: { label: "Canceled", tone: "neutral", icon: "canceled" },
    // Its job's concurrency rule stopped it for a newer run.
    replaced: { label: "Replaced", tone: "neutral", icon: "canceled" },
    // Its job's concurrency rule kept it from starting.
    skipped: { label: "Skipped", tone: "neutral" },
    missed: { label: "Missed", tone: "warning" },
    unknown: { label: "Unknown", tone: "neutral" },
  },
  // A long-running operation (a durable program, spec 023).
  program: {
    running: { label: "Running", tone: "progress" },
    waiting: { label: "Waiting", tone: "info" },
    succeeded: { label: "Succeeded", tone: "success" },
    failed: { label: "Failed", tone: "danger" },
    canceled: { label: "Canceled", tone: "neutral", icon: "canceled" },
  },
  // One step of an operation's timeline.
  step: {
    done: { label: "Done", tone: "success" },
    active: { label: "Running", tone: "progress" },
    failed: { label: "Failed", tone: "danger" },
    canceled: { label: "Canceled", tone: "neutral", icon: "canceled" },
  },
};

/** The default icon of a tone. */
export function toneIcon(tone: StatusTone): StatusIcon {
  return TONE_ICON[tone];
}

/**
 * A state's label, tone and icon. A state the vocabulary does not know reads as itself, neutral:
 * the server may grow states before the console learns them, and a server string such as
 * `constructor` is never a table key.
 */
export function statusView(domain: StatusDomain, state: unknown): StatusView {
  const table = VOCABULARY[domain];
  const key = typeof state === "string" ? state : "";
  if (Object.hasOwn(table, key)) {
    const entry = table[key] as Entry;
    return { label: entry.label, tone: entry.tone, icon: entry.icon ?? TONE_ICON[entry.tone] };
  }
  return { label: key || "Unknown", tone: "neutral", icon: "dot" };
}

/** Every state the vocabulary knows for a domain (filters and legends list them). */
export function statusStates(domain: StatusDomain): string[] {
  return Object.keys(VOCABULARY[domain]);
}
