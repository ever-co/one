// ── what the jobs API answers (spec 040 decision 28) ──────────────────────────────────────────

/** A job, as `jobs.list` and `jobs.get` answer it; `next` comes only from `jobs.get`. */
export interface Job {
  id: string;
  /** The resource it belongs to; for a server's task, the server's target. */
  resource_id: string;
  environment_id: string | null;
  name: string;
  /** `resource`, `standalone`, `server-task` or `host-task`. */
  scope: string;
  schedule: string | null;
  timezone: string | null;
  process: string | null;
  command: string[];
  suspended: boolean;
  suspend_reason: string | null;
  consecutive_failures: number;
  max_consecutive_failures: number;
  last_run_id: string | null;
  last_status: string | null;
  last_ended_at: string | null;
  /** Its next five occurrences, in UTC (RFC 3339). */
  next?: string[];
}

/** A page of jobs, newest first; `next` asks for the page after (`?before=`). */
export interface JobPage {
  jobs: Job[];
  next: string | null;
}

/** A server's tasks, with whether its host tasks are on and the host user they run as. */
export interface ServerTaskPage extends JobPage {
  host_tasks?: { enabled: boolean; run_as: string };
}

/** A run, as `jobs.runs.get` and `jobs.runs.list` answer it. */
export interface Run {
  id: string;
  /** `null` for a command run once. */
  job_id: string | null;
  /** `schedule`, `manual` (run now), `api` (a command run once), `deploy` or `system`. */
  trigger: string;
  attempt: number;
  process: string | null;
  command: string[];
  status: string;
  exit_code: number | null;
  reason: string | null;
  error: string | null;
  /** The last lines of its output (at most 20 lines and 4 KiB), once it has ended. */
  tail: string | null;
  /** The program that runs it; a run a server started by itself has none. */
  program_id: string | null;
  started_at: string | null;
  ended_at: string | null;
  created_at: string;
}

/** A page of runs, newest first. */
export interface RunPage {
  runs: Run[];
  next: string | null;
}

/** What a start answers: the run's id, and for a server's built-in task how it ended. */
export interface Started {
  id: string;
  status?: string;
  tail?: string | null;
  error?: string | null;
  replayed?: boolean;
}

/** The states the workspace's jobs are filtered by, as the API takes them (`state=`). */
export const STATE_FILTERS = [
  { value: "", label: "All jobs", none: "No jobs yet" },
  { value: "failing", label: "Failing", none: "No failing jobs" },
  { value: "suspended", label: "Suspended", none: "No suspended jobs" },
  { value: "missed", label: "Missed their last occurrence", none: "No job missed its occurrence" },
] as const;

// ── who may do what: the same rights the server asks for ──────────────────────────────────────

type Can = (permission: string) => boolean;

/** A job of a server: one of its built-in tasks, or a host task. */
export function isServerTask(job: Pick<Job, "scope">): boolean {
  return job.scope === "server-task" || job.scope === "host-task";
}

/**
 * Whether a job's environment is protected, as far as the page knows: `unknown` while it is read,
 * and when it cannot be read.
 */
export type Protection = "open" | "protected" | "unknown";

/**
 * Whether someone may run something in an environment (spec 040 decision 20): `jobs:run`, and in
 * a protected environment `jobs:run-protected` too. An environment not known yet is taken as
 * protected.
 */
export function mayRunIn(can: Can, protection: Protection): boolean {
  return can("jobs:run") && (protection === "open" || can("jobs:run-protected"));
}

/**
 * Whether someone may run `job` now. A host task needs `jobs:host-tasks` besides `jobs:run`, and
 * its server's host tasks on (`hostTasksOn`; a list that does not know leaves it to the server).
 */
export function mayRunJob(
  can: Can,
  job: Pick<Job, "scope">,
  protection: Protection,
  hostTasksOn = true,
): boolean {
  if (!isServerTask(job)) return mayRunIn(can, protection);
  return can("jobs:run") && (job.scope !== "host-task" || (hostTasksOn && can("jobs:host-tasks")));
}

/** Whether someone may suspend or resume `job`. One without a schedule has nothing to suspend. */
export function maySuspend(can: Can, job: Pick<Job, "scope" | "schedule">): boolean {
  return (
    Boolean(job.schedule) &&
    can("jobs:write") &&
    (job.scope !== "host-task" || can("jobs:host-tasks"))
  );
}

// ── the requests ──────────────────────────────────────────────────────────────────────────────

const q = encodeURIComponent;

/** A server's tasks; `server` is the server (`srv_…`) or its target (`tgt_…`). */
export const serverTasksPath = (server: string) => `/v1/jobs/servers/${q(server)}/tasks`;

const taskPath = (job: Pick<Job, "resource_id" | "name">) =>
  `${serverTasksPath(job.resource_id)}/${q(job.name)}`;

/**
 * Runs `job` now. A job of a resource takes `key`, so a request sent again after its answer was
 * lost finds the run it started; a server's task has a route of its own, which takes no key.
 */
export function runNowRequest(job: Job, key: string): { path: string; body: unknown } {
  return isServerTask(job)
    ? { path: `${taskPath(job)}/trigger`, body: {} }
    : { path: `/v1/jobs/${q(job.id)}/trigger`, body: { key } };
}

/** Suspends or resumes `job`. */
export function suspendRequest(job: Job, suspended: boolean): { path: string; body: unknown } {
  return isServerTask(job)
    ? { path: taskPath(job), body: { suspended } }
    : { path: `/v1/jobs/${q(job.id)}/${suspended ? "suspend" : "resume"}`, body: {} };
}

/** The most seconds a run may take (a day). */
export const MAX_TIMEOUT_S = 86_400;

/** What the "Run a command" form holds. */
export interface RunForm {
  line: string;
  process: string;
  timeout: string;
  inReplica: boolean;
}

/** The body of `jobs.run` for what the form holds, or what to correct and in which field. */
export function runBody(
  form: RunForm,
):
  | { ok: true; body: { command: string[]; process?: string; timeout_s?: number; mode?: "exec" } }
  | { ok: false; field: "line" | "timeout"; why: string } {
  const command = splitCommand(form.line);
  if (!command) return { ok: false, field: "line", why: "A quote is opened and never closed." };
  if (!command[0]) return { ok: false, field: "line", why: "Write the command to run." };
  const timeout = form.timeout.trim();
  const seconds = Number(timeout);
  if (timeout && !(/^\d+$/.test(timeout) && seconds >= 1 && seconds <= MAX_TIMEOUT_S)) {
    return {
      ok: false,
      field: "timeout",
      why: `Write a whole number of seconds, from 1 to ${MAX_TIMEOUT_S}.`,
    };
  }
  const process = form.process.trim();
  return {
    ok: true,
    body: {
      command,
      ...(process ? { process } : {}),
      ...(timeout ? { timeout_s: seconds } : {}),
      ...(form.inReplica ? { mode: "exec" as const } : {}),
    },
  };
}

/** Whether `name` may name a host task, by the server's own rule. */
export const validTaskName = (name: string) => /^[a-z][a-z0-9-]{0,40}$/.test(name);

// ── how they read ─────────────────────────────────────────────────────────────────────────────

/** How a job stands. */
export function jobState(job: Job): {
  label: string;
  tone: "neutral" | "success" | "warning" | "danger";
  icon?: "paused";
} {
  if (job.suspended) {
    return {
      label: job.suspend_reason === "auto_disabled" ? "Suspended after failures" : "Suspended",
      tone: "warning",
      icon: "paused",
    };
  }
  if (job.consecutive_failures > 0) {
    return {
      label:
        job.consecutive_failures === 1
          ? "Failing"
          : `Failing, ${job.consecutive_failures} in a row`,
      tone: "danger",
    };
  }
  return job.schedule
    ? { label: "Active", tone: "success" }
    : { label: "On demand", tone: "neutral" };
}

/** When a job runs: its cron expression and zone (UTC without one), or only when asked. */
export function scheduleWords(job: Pick<Job, "schedule" | "timezone">): string {
  return job.schedule ? `${job.schedule} (${job.timezone ?? "UTC"})` : "Only when run by hand";
}

/** What a server's task does, as a person reads it; `null` for a job of a resource. */
export function taskWords(job: Job): string | null {
  if (!isServerTask(job)) return null;
  switch (job.name) {
    case "engine.prune":
      return "Removes the images nothing on the server needs";
    case "os.updates_check":
      return "Lists the pending system updates, and installs none";
    default:
      return commandText(job.command);
  }
}

const TRIGGERS: Record<string, string> = {
  schedule: "On its schedule",
  manual: "Run now",
  api: "Run once",
  deploy: "By a deploy",
  system: "By the platform",
};

/** What started a run. */
export function triggerWords(trigger: string): string {
  return Object.hasOwn(TRIGGERS, trigger) ? (TRIGGERS[trigger] as string) : trigger;
}

const REASONS: Record<string, string> = {
  oom: "It ran out of memory and was stopped.",
  start_error: "It could not start.",
  not_reported: "Its server sent no report of it.",
};

/** Why a run ended as it did, where its status does not say it already. */
export function reasonWords(run: Pick<Run, "reason" | "error">): string | null {
  if (run.error) return run.error;
  return run.reason && Object.hasOwn(REASONS, run.reason) ? (REASONS[run.reason] as string) : null;
}

/** Whether a run still goes. */
export const runActive = (run: Pick<Run, "status">) =>
  run.status === "pending" || run.status === "running";

/**
 * Whether a run can be stopped from here: it goes, and a program runs it. What a server fires by
 * itself has no program, and stops at its own deadline.
 */
export const stoppable = (run: Pick<Run, "status" | "program_id">) =>
  runActive(run) && Boolean(run.program_id);

/** How long a run took: "0.4 s", "42 s", "3 min 5 s", "2 h 4 min"; `null` until it has ended. */
export function runDuration(run: Pick<Run, "started_at" | "ended_at">): string | null {
  const ms = Date.parse(run.ended_at ?? "") - Date.parse(run.started_at ?? "");
  if (!Number.isFinite(ms) || ms < 0) return null;
  if (ms < 1_000) return `${(ms / 1_000).toFixed(1)} s`;
  const s = Math.round(ms / 1_000);
  if (s < 60) return `${s} s`;
  if (s < 3_600) return s % 60 ? `${Math.floor(s / 60)} min ${s % 60} s` : `${s / 60} min`;
  const min = Math.floor((s % 3_600) / 60);
  return min ? `${Math.floor(s / 3_600)} h ${min} min` : `${Math.floor(s / 3_600)} h`;
}

/** `iso` read in `zone` (an IANA zone; the viewer's own when absent). */
export function inZone(iso: string, zone?: string | null): string {
  const at = new Date(iso);
  if (Number.isNaN(at.getTime())) return iso;
  const style = { dateStyle: "medium", timeStyle: "short" } as const;
  try {
    return new Intl.DateTimeFormat(undefined, { ...style, timeZone: zone ?? undefined }).format(at);
  } catch {
    // A zone this browser does not know: the instant itself, in UTC.
    return at.toISOString();
  }
}

// ── pages ─────────────────────────────────────────────────────────────────────────────────────

/**
 * The rows of a list loaded in pages, newest first, after its first page was read again. The first
 * page is what the server says now, so a row it no longer has is gone; a row older than its last
 * one stays as it was read. `older` may hold rows of the first page too, and a row twice: the last
 * one counts.
 */
export function joinPages<T extends { id: string }>(
  first: { rows: T[]; next: string | null },
  older: T[],
): T[] {
  const last = first.rows.at(-1);
  if (!first.next || !last) return first.rows;
  const byId = new Map(older.filter((r) => r.id < last.id).map((r) => [r.id, r]));
  return [...first.rows, ...[...byId.values()].sort((a, b) => (a.id < b.id ? 1 : -1))];
}

// ── command lines ─────────────────────────────────────────────────────────────────────────────

/**
 * A command line as its arguments, split the way a shell splits words: at spaces, except inside
 * single or double quotes, with `\` keeping the next character as it is. Nothing is expanded and
 * no shell runs it. `null` when a quote is not closed.
 */
export function splitCommand(line: string): string[] | null {
  const words: string[] = [];
  let word = "";
  let started = false;
  let quote: string | null = null;
  for (let i = 0; i < line.length; i++) {
    const c = line[i] as string;
    const next = line[i + 1];
    if (quote === "'") {
      if (c === "'") quote = null;
      else word += c;
    } else if (c === "\\" && next !== undefined && (!quote || next === '"' || next === "\\")) {
      word += next;
      started = true;
      i++;
    } else if (quote) {
      if (c === quote) quote = null;
      else word += c;
    } else if (c === '"' || c === "'") {
      quote = c;
      started = true;
    } else if (/\s/.test(c)) {
      if (started) words.push(word);
      word = "";
      started = false;
    } else {
      word += c;
      started = true;
    }
  }
  if (quote) return null;
  if (started) words.push(word);
  return words;
}

/** Arguments as one line a shell reads back as the same arguments. */
export function commandLine(command: string[]): string {
  return command
    .map((a) => (/^[\w@%+=:,./-]+$/.test(a) ? a : `'${a.replaceAll("'", "'\\''")}'`))
    .join(" ");
}

/** A command as a person reads it: a script run by a shell is the script alone. */
export function commandText(command: string[]): string {
  const [shell, flag, script] = command;
  return command.length === 3 && (shell === "sh" || shell === "bash") && flag === "-c" && script
    ? script
    : commandLine(command);
}

/** The same run from a terminal; `null` for a run inside a replica, which the CLI does not start. */
export function runCli(
  resource: string,
  body: { command: string[]; process?: string; timeout_s?: number; mode?: "exec" },
): string | null {
  if (body.mode) return null;
  return [
    "ever-one run",
    resource,
    ...(body.process ? [`--process ${commandLine([body.process])}`] : []),
    ...(body.timeout_s ? [`--timeout ${body.timeout_s}`] : []),
    "--",
    commandLine(body.command),
  ].join(" ");
}
