/**
 * A deploy flow as the follow page reads it (spec 083 plan §8, screen 4), and what each part of it
 * means in words. The server is the truth: every field is read as data of any shape, so a value
 * that is not what the page expects reads as text or as nothing, never as a broken page.
 */
import type { StatusDomain, StatusIcon, StatusTone } from "@ever-one/ui";

/** One step of a flow, as `GET /v1/deploy-flow/flows/{flow}` answers it. */
export interface Step {
  seq: number;
  op: string;
  subject: string;
  state: string;
  object: string | null;
  error: string | null;
  /** What the step recorded (the deploy's `requested` run, its program); never a value. */
  detail: Record<string, unknown>;
}

/** A flow as `GET /v1/deploy-flow/flows/{flow}` answers it (never a value of a variable). */
export interface FlowView {
  id: string;
  status: string;
  surface: string;
  created_by: string;
  created_at: string;
  updated_at: string;
  finished_at: string | null;
  input: unknown;
  detection: unknown;
  findings: unknown;
  plan: unknown;
  plan_hash: string | null;
  program: string | null;
  result: unknown;
  diagnosis: unknown;
  steps: unknown;
}

export const record = (v: unknown): Record<string, unknown> =>
  v !== null && typeof v === "object" && !Array.isArray(v) ? (v as Record<string, unknown>) : {};
export const list = (v: unknown): unknown[] => (Array.isArray(v) ? v : []);
/** A string or a number as text; anything else is no text. */
export const text = (v: unknown): string =>
  typeof v === "string" ? v : typeof v === "number" && Number.isFinite(v) ? String(v) : "";

/** The flow's steps, in order, each field as text. */
export function stepsOf(flow: FlowView): Step[] {
  return list(flow.steps)
    .map((raw) => {
      const s = record(raw);
      return {
        seq: typeof s.seq === "number" ? s.seq : 0,
        op: text(s.op),
        subject: text(s.subject),
        state: text(s.state),
        object: text(s.object) || null,
        error: text(s.error) || null,
        detail: record(s.detail),
      };
    })
    .sort((a, b) => a.seq - b.seq);
}

/**
 * Whether the flow's deploy began, by the server's own rule (`deploy_began`): a `deploy` step that
 * has an object, ran (running, done or failed), or was requested. Once it began, an undo takes
 * nothing back: what the flow made stays.
 */
export function deployBegan(steps: Step[]): boolean {
  return steps.some(
    (s) =>
      s.op === "deploy" &&
      (s.object !== null ||
        s.state === "running" ||
        s.state === "done" ||
        s.state === "failed" ||
        Object.hasOwn(s.detail, "requested")),
  );
}

const OPS: Record<string, (subject: string) => string> = {
  ensure_connection: (s) => `Connect to ${s || "the Git host"}`,
  create_project: (s) => `Create the project ${s}`,
  create_environment: (s) => `Create the environment ${s}`,
  create_database: (s) => `Create the database ${s}`,
  create_resource: (s) => `Create the app ${s}`,
  set_variable: (s) => `Set the variable ${s}`,
  bind_domain: (s) => `Give it the address ${s}`,
  register_trigger: (s) => `Deploy every push to ${s}`,
  deploy: (s) => `Deploy ${s}`,
};

/** What an operation does, in words: `create_project`, `shop` → "Create the project shop". */
export function opWords(op: string, subject: string): string {
  const words = Object.hasOwn(OPS, op) ? OPS[op] : undefined;
  return words ? words(subject).trim() : `${op} ${subject}`.trim();
}

const MADE: Record<string, string> = {
  ensure_connection: "the connection",
  create_project: "the project",
  create_environment: "the environment",
  create_database: "the database",
  create_resource: "the app",
};

/** What an operation made, named: `create_project` → "the project". */
export function madeWords(op: string): string {
  return (Object.hasOwn(MADE, op) ? MADE[op] : undefined) ?? op.replace(/_/g, " ");
}

/** A chip: a state of the shared vocabulary, or one of the page's own. */
export type Chip =
  | { domain: StatusDomain; state: string }
  | { tone: StatusTone; label: string; icon?: StatusIcon };

const STEP: Record<string, Chip> = {
  pending: { tone: "neutral", label: "Waiting", icon: "dashed" },
  running: { domain: "step", state: "active" },
  done: { domain: "step", state: "done" },
  reused: { tone: "success", label: "Reused" },
  skipped: { tone: "neutral", label: "Skipped" },
  failed: { domain: "step", state: "failed" },
  undone: { tone: "warning", label: "Taken back", icon: "canceled" },
};

/** A step's state as a chip; a state the page does not know reads as itself. */
export function stepChip(state: string): Chip {
  return (
    (Object.hasOwn(STEP, state) ? STEP[state] : undefined) ?? {
      tone: "neutral",
      label: state || "Unknown",
    }
  );
}

const FLOW: Record<string, Chip> = {
  detected: { tone: "info", label: "Detected" },
  planned: { tone: "info", label: "Planned" },
  applying: { domain: "program", state: "running" },
  succeeded: { domain: "program", state: "succeeded" },
  failed: { domain: "program", state: "failed" },
  canceled: { domain: "program", state: "canceled" },
};

/** A flow's status as a chip. */
export function flowChip(status: string): Chip {
  return (
    (Object.hasOwn(FLOW, status) ? FLOW[status] : undefined) ?? {
      tone: "neutral",
      label: status || "Unknown",
    }
  );
}

/** Whether the flow has ended: nothing it shows changes any more. */
export function ended(status: string): boolean {
  return status === "succeeded" || status === "failed" || status === "canceled";
}

/**
 * Whether the flow moves on its own, so the page polls it while the stream is down: it runs (or
 * has a status the page does not know). One detected or planned waits for someone to confirm it,
 * and its events still reach the page while the stream is live.
 */
export function moving(status: string): boolean {
  return !ended(status) && status !== "detected" && status !== "planned";
}

const REASONS: Record<string, string> = {
  builder_unavailable:
    "this installation has no builder yet, so nothing was built or started (the project and the app exist)",
  deploy_unavailable:
    "this installation has no deploy pipeline yet, so nothing was started (the project and the app exist)",
  edge_unavailable: "the edge that gives an address is not installed here",
  not_deployed: "nothing was deployed",
  no_route: "the app has no public route",
};

/** Why something was not done, in words (a code the page does not know reads as itself). */
export function reasonWords(code: string): string {
  return (Object.hasOwn(REASONS, code) ? REASONS[code] : undefined) ?? code.replace(/_/g, " ");
}

/** Something an undo took back or kept. */
export interface Taken {
  op: string;
  object: string;
  why: string;
}

const takenOf = (v: unknown): Taken[] =>
  list(v).map((raw) => {
    const t = record(raw);
    return { op: text(t.op), object: text(t.object), why: text(t.why) };
  });

/** What an undo took back and kept: its lists, written only when it ran before the deploy began. */
export interface TakenBack {
  removed: Taken[];
  kept: Taken[];
}

/**
 * How much of what the flow made its undo took back, by its lists alone: all of it, part (the rest
 * kept), none (all of it kept), or it had made nothing to take back. Each kept entry is something
 * the flow made and the undo did not remove, a removal that failed on its last attempt among them
 * (`program.rs`), so words that say what was made was taken back hold only for "all".
 */
export function takenShare(taken: TakenBack): "all" | "part" | "none" | "nothing" {
  if (taken.removed.length > 0) return taken.kept.length > 0 ? "part" : "all";
  return taken.kept.length > 0 ? "none" : "nothing";
}

/**
 * The undo's lists, or `null` when nothing was taken back: the deploy had begun (the undo then
 * removes nothing and writes no lists), or the result holds no lists.
 */
function takenBackOf(flow: FlowView, began: boolean): TakenBack | null {
  const result = record(flow.result);
  if (began || !(Array.isArray(result.removed) || Array.isArray(result.kept))) return null;
  return { removed: takenOf(result.removed), kept: takenOf(result.kept) };
}

/** What a failed deploy's diagnosis says (the server sends no log lines with it). */
export interface Diagnosis {
  step: string;
  cause: string;
  fix: string;
  next: string;
}

/** How a flow ended, or that it has not. */
export type Ending =
  | { kind: "running" }
  | { kind: "not_started"; status: "detected" | "planned" }
  | { kind: "unknown"; status: string }
  | {
      kind: "deployed";
      address: string | null;
      why: string | null;
      project: string;
      commit: string;
    }
  | { kind: "nothing_deployed"; why: string; project: string }
  | { kind: "diagnosed"; diagnosis: Diagnosis; project: string; resource: string }
  /** The daily prune ended a flow its program left unfinished: the undo did not finish. */
  | { kind: "cleanup_unfinished"; cause: string }
  /** Failed, with nothing taken back (`taken` null), or with what the undo took back and kept. */
  | { kind: "failed"; failed: Step | null; began: boolean; taken: TakenBack | null }
  | { kind: "canceled"; began: boolean; taken: TakenBack | null };

/** The project the flow made or used, by the name its plan gave it. */
export function projectOf(flow: FlowView): string {
  return text(record(flow.result).project) || text(record(record(flow.plan).names).project);
}

/** The app the flow made (`res_…`), from its step. */
export function resourceOf(flow: FlowView): string {
  return (
    text(record(flow.result).resource) ||
    (stepsOf(flow).find((s) => s.op === "create_resource")?.object ?? "")
  );
}

/**
 * How `flow` ended. A flow that succeeded without a deployment ended "nothing deployed", never
 * "deployed". A failure with the deploy's diagnosis failed in its deploy (what it made stays, a
 * retry deploys again); one the prune settled (`step: "undo"`) left its clean-up unfinished. Any
 * other failure, and every cancel, says something was taken back only when the undo's lists say so:
 * an undo removes nothing once the deploy began.
 */
export function endingOf(flow: FlowView): Ending {
  const result = record(flow.result);
  const steps = stepsOf(flow);
  const began = deployBegan(steps);
  switch (flow.status) {
    case "applying":
      return { kind: "running" };
    case "detected":
    case "planned":
      return { kind: "not_started", status: flow.status };
    case "succeeded": {
      const project = projectOf(flow);
      if (!text(result.deployment)) {
        return {
          kind: "nothing_deployed",
          why: reasonWords(text(result.address_reason) || "not_deployed"),
          project,
        };
      }
      const address = text(result.address);
      // Only a web address is a link: anything else the server says is shown as text.
      const safe = /^https?:\/\//i.test(address) ? address : null;
      return {
        kind: "deployed",
        address: safe,
        why: safe ? null : reasonWords(text(result.address_reason) || "no_route"),
        project,
        commit: text(result.commit),
      };
    }
    case "failed": {
      const d = record(flow.diagnosis);
      if (text(d.step) === "undo") {
        return {
          kind: "cleanup_unfinished",
          cause: text(d.cause) || "the create program ended without finishing the flow",
        };
      }
      if (Object.keys(d).length > 0) {
        return {
          kind: "diagnosed",
          diagnosis: {
            step: text(d.step) || "deploy",
            cause: text(d.cause) || "the deployment failed",
            fix: text(d.fix),
            next: text(d.next) || "retry",
          },
          project: projectOf(flow),
          resource: resourceOf(flow),
        };
      }
      return {
        kind: "failed",
        failed: steps.find((s) => s.state === "failed") ?? null,
        began,
        taken: takenBackOf(flow, began),
      };
    }
    case "canceled":
      return { kind: "canceled", began, taken: takenBackOf(flow, began) };
    default:
      return { kind: "unknown", status: flow.status };
  }
}

/** What the flow deploys, as a person names it: the repository, or the image. */
export function subjectOf(flow: FlowView): string {
  const source = record(record(flow.detection).source);
  const input = record(flow.input);
  return (
    text(source.repo) ||
    text(source.image) ||
    text(record(input.detect).repository) ||
    text(input.repository) ||
    flow.id
  );
}

/** What a diagnosis's `next` offers: a page to go to, a retry, or the docs. */
export type NextStep =
  | { kind: "link"; label: string; href: string }
  | { kind: "retry"; label: string }
  | { kind: "docs"; label: string; page: string };

/** The way a deploy's diagnosis is acted on; where its object is unknown, the docs say how. */
export function nextStep(next: string, project: string, resource: string): NextStep {
  const docs: NextStep = {
    kind: "docs",
    label: "Read what to do",
    page: "platform/deploy-from-git#when-a-deploy-fails",
  };
  switch (next) {
    case "retry":
      return { kind: "retry", label: "Retry the deploy" };
    case "fix_variable":
      return project
        ? {
            kind: "link",
            label: "Set the variable",
            href: `/projects/${encodeURIComponent(project)}/variables`,
          }
        : docs;
    case "change_port":
      return resource
        ? {
            kind: "link",
            label: "Change the port",
            href: `/r/${encodeURIComponent(resource)}/processes`,
          }
        : docs;
    case "increase_memory":
      return resource
        ? {
            kind: "link",
            label: "Give it more memory",
            href: `/r/${encodeURIComponent(resource)}/processes`,
          }
        : docs;
    default:
      // `ask_operator`: the operator chat is not part of this installation; the docs say who to ask.
      return { ...docs, label: "Who to ask" };
  }
}
