/**
 * The discovery API as the page calls it (spec 080 §5), and what its refusals mean in words.
 * Lists are read page by page up to 6,000 rows (a place carries at most 5,000 items); a list
 * that has more says so (`truncated`), and the page tells the person.
 */
import { ApiProblem, api, problemMessage } from "@ever-one/plugin-sdk";
import {
  type Adoption,
  type Item,
  type ItemDetail,
  list,
  type Plan,
  record,
  type Scan,
  type SourcesAnswer,
  scanErrorWords,
  sourceParam,
  text,
} from "./model";

const PAGE = 500;
/** 5,000 items is the most a place carries; a few more pages than that is a loop. */
export const MAX_PAGES = 12;

/** Rows of a list, and whether the list has more than were read. */
export interface Listed<T> {
  rows: T[];
  truncated: boolean;
}

async function all<T>(path: string, field: string): Promise<Listed<T>> {
  const out: T[] = [];
  let cursor: string | null = null;
  for (let page = 0; page < MAX_PAGES; page++) {
    const sep = path.includes("?") ? "&" : "?";
    const after: string = cursor ? `&cursor=${encodeURIComponent(cursor)}` : "";
    const answer: Record<string, unknown> = await api.get<Record<string, unknown>>(
      `${path}${sep}limit=${PAGE}${after}`,
    );
    const rows = answer[field];
    if (Array.isArray(rows)) out.push(...(rows as T[]));
    cursor = typeof answer.next === "string" && answer.next ? answer.next : null;
    if (!cursor) return { rows: out, truncated: false };
  }
  return { rows: out, truncated: true };
}

export const discovery = {
  sources: () => api.get<SourcesAnswer>("/v1/discovery/sources"),

  /** Every item of a place: present ones, and the gone ones too when asked. */
  items: async (place: { kind: string; id: string }, withGone: boolean): Promise<Listed<Item>> => {
    const source = encodeURIComponent(sourceParam(place));
    const present = all<Item>(`/v1/discovery/items?source=${source}`, "items");
    const gone = withGone
      ? all<Item>(`/v1/discovery/items?source=${source}&gone=true`, "items")
      : Promise.resolve({ rows: [], truncated: false });
    const [now, then] = await Promise.all([present, gone]);
    return { rows: [...now.rows, ...then.rows], truncated: now.truncated || then.truncated };
  },

  item: (id: string) => api.get<ItemDetail>(`/v1/discovery/items/${encodeURIComponent(id)}`),

  /** A place's scans, newest first (30 are kept per place). */
  scans: async (place: { kind: string; id: string }): Promise<Scan[]> => {
    const source = encodeURIComponent(sourceParam(place));
    const answer = await api.get<{ scans?: unknown }>(
      `/v1/discovery/scans?source=${source}&limit=30`,
    );
    return list(answer?.scans).filter(
      (s): s is Scan => s !== null && typeof s === "object" && !Array.isArray(s),
    );
  },

  scan: (place: { kind: string; id: string }) =>
    api.post<Scan>("/v1/discovery/scans", { source_kind: place.kind, source_id: place.id }),

  plan: (items: string[]) => api.post<Plan>("/v1/discovery/plans", { items }),

  adopt: (body: {
    items: string[];
    digest: string;
    names?: Record<string, string>;
    project?: string;
    environment?: string;
  }) => api.post<{ adoptions: Adoption[] }>("/v1/discovery/adoptions", body),

  /**
   * The adoption in force that made the resource `id` (spec 080), if any; without one, whether one
   * that made it was released. Neither: its adoption is still being made (or was cut short, and the
   * hourly sweep removes the resource).
   */
  adoptionOf: async (
    resource: string,
  ): Promise<{ adoption: Adoption | null; released: boolean }> => {
    const first = async (active: boolean): Promise<Adoption | null> => {
      const answer = await api.get<{ adoptions?: unknown }>(
        `/v1/discovery/adoptions?resource=${encodeURIComponent(resource)}${active ? "" : "&active=false"}&limit=1`,
      );
      const one = list(answer?.adoptions)[0];
      return one && typeof one === "object" ? (one as Adoption) : null;
    };
    const adoption = await first(true);
    if (adoption) return { adoption, released: false };
    return { adoption: null, released: (await first(false)) !== null };
  },

  /** Reads an adopted thing where it runs: `status` or `logs`. */
  inspect: (adoption: string, verb: string, args?: Record<string, unknown>) =>
    api.post<unknown>(
      `/v1/discovery/adoptions/${encodeURIComponent(adoption)}/inspect`,
      args ? { verb, args } : { verb },
    ),

  /** Changes an adopted thing where it runs, named `key` (the same name is the same act). */
  act: (adoption: string, verb: string, key: string) =>
    api.post<unknown>(
      `/v1/discovery/adoptions/${encodeURIComponent(adoption)}/actions`,
      { verb },
      { idempotencyKey: key },
    ),

  /** The workspace's adoptions in force, newest first. */
  adoptions: () => all<Adoption>("/v1/discovery/adoptions", "adoptions"),

  release: (id: string) =>
    api.delete<Adoption>(`/v1/discovery/adoptions/${encodeURIComponent(id)}`),
};

/** A team member as the teams plugin lists them (used only to name who adopted what). */
export interface Member {
  account_id: string;
  name: string | null;
  email: string;
}

/** The team's members, or none when the list cannot be read (a role without access to it). */
export async function members(): Promise<Member[]> {
  try {
    return await api.get<Member[]>("/v1/teams/current/members");
  } catch {
    return [];
  }
}

/** A project an adopted thing may go to (as the projects plugin lists them). */
export interface ProjectChoice {
  slug: string;
  name: string;
}

/**
 * The team's projects to pick from, or `null` when they cannot be read (a role without access, a
 * build without projects): the plan sheet then offers the default only.
 */
export async function projectChoices(): Promise<ProjectChoice[] | null> {
  try {
    const answer = await api.get<unknown>("/v1/projects");
    const rows = Array.isArray(answer) ? answer : list(record(answer).projects);
    return rows.flatMap((p) => {
      const r = record(p);
      const slug = text(r.slug);
      return slug ? [{ slug, name: text(r.name) || slug }] : [];
    });
  } catch {
    return null;
  }
}

/** The environments a project has, by name, or `null` when they cannot be read. */
export async function environmentChoices(project: string): Promise<string[] | null> {
  try {
    const answer = await api.get<unknown>(
      `/v1/resources/environments?project=${encodeURIComponent(project)}`,
    );
    const rows = Array.isArray(answer) ? answer : list(record(answer).environments);
    return rows.map((e) => text(record(e).name)).filter(Boolean);
  } catch {
    return null;
  }
}

/** The discovery refusal a problem carries (`scan-rate-limited` → `scan_rate_limited`). */
export function reasonOf(error: unknown): string | null {
  return error instanceof ApiProblem ? error.kind.replace(/-/g, "_") : null;
}

/**
 * A refusal as one sentence. The discovery plugin puts its reason at the head of the detail
 * (`adoption_refused: cannot adopt …`); the reason is for programs, the rest is for people.
 */
export function say(error: unknown): string {
  if (error instanceof ApiProblem) {
    const text = error.detail.replace(/^[a-z]+(?:[_-][a-z]+)+:\s*/, "").trim();
    if (text) {
      const sentence = text.charAt(0).toUpperCase() + text.slice(1);
      return /[.!?]$/.test(sentence) ? sentence : `${sentence}.`;
    }
  }
  return problemMessage(error);
}

/** Why a scan was not made, as one sentence. */
export function scanProblem(error: unknown): string {
  if (error instanceof ApiProblem) {
    if (error.status === 403) return "Your role cannot scan places. Ask a team admin for access.";
    if (error.status === 404) return "This place is not one of this team's any more.";
    const reason = reasonOf(error) ?? "";
    const words = scanErrorWords(reason);
    if (words !== scanErrorWords("")) return words.charAt(0).toUpperCase() + words.slice(1);
  }
  return say(error);
}
