/**
 * The deploy-flow API as the console calls it (`/v1/deploy-flow`, spec 083 plan §8): REST only,
 * the same actions as the command line and MCP.
 */
import { ApiProblem, api, idempotencyKey } from "@ever-one/plugin-sdk";
import type { FlowView } from "./flow";

const BASE = "/v1/deploy-flow";

/** A create's answer: the flow, its status, and where to read it. */
export interface Created {
  flow: string;
  status: string;
  poll: string;
}

export const deployFlow = {
  get: (flow: string) => api.get<FlowView>(`${BASE}/flows/${encodeURIComponent(flow)}`),

  /**
   * The retry of a failed flow (`deploy-flow.create { flow }`): a new run that skips what was done.
   * Each attempt has a random key of its own; a flow that is not failed any more refuses it.
   */
  retry: (flow: string) =>
    api.post<Created>(`${BASE}/flows`, { flow }, { idempotencyKey: idempotencyKey() }),

  /**
   * Reads the repository (or the image) and records a flow of the caller's: never a value. With a
   * connection of the workspace, through it (a private repository of it; push to deploy).
   */
  detect: (repository: string, connection?: string) =>
    api.post<unknown>(`${BASE}/detect`, {
      repository: repository.trim(),
      surface: "console",
      ...(connection ? { connection } : {}),
    }),

  /** The plan of a detected flow with the person's choices. */
  plan: (input: Record<string, unknown>) => api.post<unknown>(`${BASE}/plans`, input),

  /**
   * The create: the plan's input with the confirmed hash and the typed values, under the key of
   * this attempt (the same key for a re-send of the same attempt, so it makes one flow).
   */
  create: (input: Record<string, unknown>, key: string) =>
    api.post<Created>(`${BASE}/flows`, input, { idempotencyKey: key }),

  /** Public repositories by name, on `host`, or on the first Git host here that searches. */
  search: (query: string, host?: string) =>
    api.get<unknown>(
      `${BASE}/search?query=${encodeURIComponent(query.trim())}${
        host ? `&host=${encodeURIComponent(host)}` : ""
      }`,
    ),

  /**
   * The Git hosts here that search public repositories, in the order a search without a host tries
   * them, or `null` when they cannot be read.
   */
  searchHosts: () => api.get<unknown>(`${BASE}/search/hosts`).catch(() => null),

  /**
   * The places the team can run things on, its own and those offered to it, each with what it lacks
   * for this flow's deploy (`deploy-flow.targets`), or `null` when they cannot be read (no compute
   * plugin, no permission to read targets).
   */
  targets: (flow: string) =>
    api.get<unknown>(`${BASE}/flows/${encodeURIComponent(flow)}/targets`).catch(() => null),
};

/**
 * The workspace's Git connections and the repositories each can read (the sources plugin, by REST:
 * plugins never import each other), for the repository screen's "Your repositories".
 */
export const sources = {
  /** The connections, or `null` when they cannot be read (no sources plugin, no permission). */
  connections: () => api.get<unknown>("/v1/sources/connections").catch(() => null),

  /** The repositories `connection` can read whose name matches `query`, newest activity first. */
  repos: (connection: string, query: string) =>
    api.get<unknown>(
      `/v1/sources/connections/${encodeURIComponent(connection)}/repos${
        query.trim() ? `?query=${encodeURIComponent(query.trim())}` : ""
      }`,
    ),
};

/** The problem kind of a refusal (`plan-changed`), or `null` for anything else. */
export function kindOf(error: unknown): string | null {
  return error instanceof ApiProblem ? error.kind : null;
}

/** The status of a refusal, or `null` when the request was never answered. */
export function statusOf(error: unknown): number | null {
  return error instanceof ApiProblem ? error.status : null;
}

/**
 * The variables a refused retry needs a value for again (`400 … a value is needed for: A, B`): a
 * value given at the create is not kept for a retry, so a variable whose step did not run needs it
 * once more. Empty for any other answer.
 */
export function valuesNeeded(error: unknown): string[] {
  if (!(error instanceof ApiProblem) || error.status !== 400) return [];
  const named = /a value is needed for: (.+)$/.exec(error.detail)?.[1] ?? "";
  return named
    .split(",")
    .map((n) => n.trim())
    .filter(Boolean);
}
