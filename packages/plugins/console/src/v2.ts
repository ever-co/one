/**
 * Console v2's pure rules (spec 008): the control messages the relay forwards, the state they add
 * up to, and the grouped command palette. No Solid, no DOM; `node --test` runs `v2.test.mjs`
 * against this file as it is (Node strips the type annotations).
 */

export interface PlanProposal {
  sessionId: string;
  projectRef: string;
  dataDiffSummary: string;
  previewRenderUrl: string;
  applied: false;
}
export interface Worker {
  workerId: string;
  sessionId: string;
  agentName: string;
  /** `unknown`: known from the session's saved state, with no report on this connection yet. */
  status: "running" | "done" | "error" | "unknown";
}
export interface HookNote {
  sessionId: string;
  event: string;
  tool?: string;
  decision: "allow" | "deny" | "ask" | "defer";
}
export interface McpPrompt {
  server: string;
  prompt: string;
  slash: string;
  source: "connected-mcp-server";
}
export interface Checkpoint {
  checkpointId: string;
  sessionId: string;
  dataRepoRef: string;
  conversationRef: string;
}
export interface ValidateReport {
  schemaErrors: string[];
  staleFacts: string[];
  contradictions: string[];
  mutated: false;
}
export interface OpNotice {
  sessionId: string;
  op: string;
  text: string;
}

/** A control message, as the relay forwards it (already checked server-side). */
export type Control =
  | { kind: "plan"; payload: PlanProposal }
  | { kind: "worker"; payload: Worker }
  | { kind: "hook"; payload: HookNote }
  | { kind: "profile"; payload: { sessionId: string; profileName: string | null } }
  | { kind: "mcp"; payload: McpPrompt[] }
  | { kind: "checkpoint"; payload: Checkpoint }
  | { kind: "validate"; payload: ValidateReport }
  | { kind: "notice"; payload: OpNotice };

/** What the panel shows. */
export interface V2State {
  plan: PlanProposal | null;
  profile: string | null;
  mcp: McpPrompt[];
  validate: ValidateReport | null;
  checkpoints: Checkpoint[];
  workers: Worker[];
  hooks: HookNote[];
  notices: OpNotice[];
}

export const EMPTY: V2State = {
  plan: null,
  profile: null,
  mcp: [],
  validate: null,
  checkpoints: [],
  workers: [],
  hooks: [],
  notices: [],
};

/** Keeps the newest `n`. */
function newest<T>(items: T[], n: number): T[] {
  return items.length > n ? items.slice(items.length - n) : items;
}

/** The state after one control message. An unknown kind changes nothing. */
export function reduce(state: V2State, message: unknown): V2State {
  if (typeof message !== "object" || message === null) return state;
  const m = message as Control;
  switch (m.kind) {
    case "plan":
      return { ...state, plan: m.payload };
    case "profile":
      return { ...state, profile: m.payload.profileName };
    case "mcp":
      return { ...state, mcp: m.payload };
    case "validate":
      return { ...state, validate: m.payload };
    case "checkpoint":
      return {
        ...state,
        checkpoints: newest(
          [
            ...state.checkpoints.filter((c) => c.checkpointId !== m.payload.checkpointId),
            m.payload,
          ],
          32,
        ),
      };
    case "worker": {
      // An update keeps the worker's place, as the relay's replay does.
      const at = state.workers.findIndex((w) => w.workerId === m.payload.workerId);
      if (at >= 0) {
        const workers = [...state.workers];
        workers[at] = m.payload;
        return { ...state, workers };
      }
      return { ...state, workers: newest([...state.workers, m.payload], 32) };
    }
    case "hook":
      return { ...state, hooks: newest([...state.hooks, m.payload], 8) };
    case "notice":
      return { ...state, notices: newest([...state.notices, m.payload], 5) };
    default:
      return state;
  }
}

export type GroupKey = "teach" | "direct" | "inspect" | "operate" | "mcp";

const GROUP_LABEL: Record<GroupKey, string> = {
  teach: "Teach",
  direct: "Direct",
  inspect: "Inspect",
  operate: "Operate",
  mcp: "MCP prompts",
};

/** One palette entry: what to type into the console. */
export interface Command {
  slash: string;
  group: GroupKey;
  source: "builtin" | "connected-mcp-server";
}

/**
 * The palette: the framework's grouped set (vendored from Zero), then the session's MCP prompts,
 * filtered by `query` (case-insensitive, on the command).
 */
export function palette(
  groups: Record<string, string[]>,
  mcp: McpPrompt[],
  query = "",
): { key: GroupKey; label: string; commands: Command[] }[] {
  const q = query.trim().toLowerCase().replace(/^\//, "");
  const keep = (slash: string) => !q || slash.toLowerCase().includes(q);
  const out: { key: GroupKey; label: string; commands: Command[] }[] = [];
  for (const key of ["teach", "direct", "inspect", "operate"] as const) {
    const commands = (groups[key] ?? [])
      .filter(keep)
      .map((slash) => ({ slash, group: key, source: "builtin" as const }));
    if (commands.length) out.push({ key, label: GROUP_LABEL[key], commands });
  }
  const prompts = mcp
    .map((p) => p.slash)
    .filter(keep)
    .map((slash) => ({ slash, group: "mcp" as const, source: "connected-mcp-server" as const }));
  if (prompts.length) out.push({ key: "mcp", label: GROUP_LABEL.mcp, commands: prompts });
  return out;
}

/** A profile name the platform accepts (`[a-z0-9][a-z0-9-]*`, at most 64). */
export function validProfile(name: string): boolean {
  return /^[a-z0-9][a-z0-9-]{0,63}$/.test(name);
}

/** What `GET /v1/console/sessions/{id}/state` returns (R66): handles and names only. */
export interface PrimitiveState {
  sessionId: string;
  activeProfileName: string | null;
  checkpointRefs: { checkpointId: string; dataRepoRef: string; conversationRef: string }[];
  backgroundWorkerIds: string[];
}

/**
 * The state with the session's saved primitives filled in where this connection has not reported
 * them yet (a re-attaching page after a restart): live reports always win.
 */
export function seed(state: V2State, saved: PrimitiveState): V2State {
  const known = new Set(state.checkpoints.map((c) => c.checkpointId));
  const checkpoints = [
    ...saved.checkpointRefs
      .filter((c) => !known.has(c.checkpointId))
      .map((c) => ({ ...c, sessionId: saved.sessionId })),
    ...state.checkpoints,
  ];
  const workers = [
    ...saved.backgroundWorkerIds
      .filter((id) => !state.workers.some((w) => w.workerId === id))
      .map((workerId) => ({
        workerId,
        sessionId: saved.sessionId,
        agentName: workerId,
        status: "unknown" as const,
      })),
    ...state.workers,
  ];
  return {
    ...state,
    profile: state.profile ?? saved.activeProfileName,
    checkpoints: newest(checkpoints, 32),
    workers: newest(workers, 32),
  };
}

/** The state with a refusal shown on the notice line. */
export function refused(state: V2State, sessionId: string, message: string): V2State {
  return {
    ...state,
    notices: newest([...state.notices, { sessionId, op: "refused", text: message }], 5),
  };
}

/** Whether a validate report found nothing. */
export function clean(report: ValidateReport): boolean {
  return (
    report.schemaErrors.length === 0 &&
    report.staleFacts.length === 0 &&
    report.contradictions.length === 0
  );
}
