/**
 * The connected-accounts API as the console calls it (`/v1/accounts`, spec 081 §7): REST only, the
 * same actions as the command line and MCP. A credential's value is sent in the body of a connect
 * and kept nowhere here; a variable's value in the body of an apply, the same way.
 */
import { ApiProblem, api, problemMessage } from "@ever-one/plugin-sdk";
import {
  type Connection,
  connectionOf,
  connectionsOf,
  type Import,
  importOf,
  list,
  type PlaceSummary,
  type Plan,
  placesOf,
  planOf,
  previewServersOf,
  providersOf,
  record,
  refusalDetail,
  text,
} from "./model";

const BASE = "/v1/accounts";
const PAGE = 200;
/** A team connects a handful of accounts; more pages than this is a loop. */
const MAX_PAGES = 10;

/** An adopt's answer: the adoption, and the install commands it shows once (`connect`). */
export interface Adopted {
  adoption: Record<string, unknown>;
  install: Record<string, unknown>;
  /**
   * An earlier try stopped after it made the server: this is the same server, with a new command
   * unless its agent has linked before.
   */
  repeated: boolean;
  /** What to do instead when no command comes (its agent linked before), else empty. */
  next: string;
  warning: string;
}

/** A plan's answer: the import it made, and its plan. */
export interface Planned {
  import: string;
  state: string;
  plan: Plan;
}

/** An apply's answer: the import, its state, the deploy flow it started. */
export interface Applied {
  import: string;
  state: string;
  flow: string;
}

export const accounts = {
  providers: async () => {
    const catalog = record(await api.get(`${BASE}/providers`));
    return {
      providers: providersOf(catalog),
      // Only offer the one-time token flow for providers that support this exact credential.
      hetznerPreview: list(catalog.previews).some((entry) => record(entry).id === "hetzner"),
    };
  },

  previewHetzner: (token: string, signal: AbortSignal) =>
    api
      .post(`${BASE}/preview`, { provider: "hetzner", fields: { token } }, { signal })
      .then(previewServersOf),

  /**
   * Every connection of the team. A disconnected one is left out unless its credential could not be
   * erased (`eraseFailing`): an admin must see it.
   */
  list: async (): Promise<Connection[]> => {
    const out: Connection[] = [];
    let cursor: string | null = null;
    for (let page = 0; page < MAX_PAGES; page++) {
      const after: string = cursor ? `&cursor=${encodeURIComponent(cursor)}` : "";
      const { rows, next } = connectionsOf(await api.get(`${BASE}?limit=${PAGE}${after}`));
      out.push(...rows);
      cursor = next;
      if (!cursor) break;
    }
    return out;
  },

  get: async (id: string): Promise<Connection> =>
    connectionOf(await api.get(`${BASE}/${encodeURIComponent(id)}`)),

  /** The connect: the body is made by `connectBody` when the person presses the button. */
  connect: async (body: unknown): Promise<Connection> => connectionOf(await api.post(BASE, body)),

  verify: async (id: string): Promise<Connection> =>
    connectionOf(await api.post(`${BASE}/${encodeURIComponent(id)}/verify`)),

  /** Disconnects: whether every field of the credential is erased with every version. */
  disconnect: async (id: string): Promise<{ erased: boolean }> => {
    const answer = record(await api.delete(`${BASE}/${encodeURIComponent(id)}`));
    return { erased: answer.credential_erased === true };
  },

  /**
   * Discovery's places, for each account's last scan and items; `null` when discovery cannot be
   * read (no permission, or it failed): the list then shows dashes, never "never".
   */
  places: async (): Promise<Map<string, PlaceSummary> | null> => {
    try {
      return placesOf(await api.get("/v1/discovery/sources"));
    } catch {
      return null;
    }
  },

  /** Adopts a server an account holds: by a pasted command, or over SSH. */
  adopt: async (body: Record<string, unknown>): Promise<Adopted> => {
    const a = record(await api.post(`${BASE}/adoptions`, body));
    return {
      adoption: record(a.adoption),
      install: record(a.install),
      repeated: a.repeated === true,
      next: text(a.next),
      warning: text(a.warning),
    };
  },

  adoption: async (id: string) =>
    record(await api.get(`${BASE}/adoptions/${encodeURIComponent(id)}`)),

  /** Plans an import of a project an account holds (`item`) or of a project file (`file`). */
  plan: async (body: Record<string, unknown>): Promise<Planned> => {
    const a = record(await api.post(`${BASE}/imports`, body));
    return { import: text(a.import), state: text(a.state), plan: planOf(a) };
  },

  import: async (id: string): Promise<Import> =>
    importOf(await api.get(`${BASE}/imports/${encodeURIComponent(id)}`)),

  /** The apply, under the screen's one key: a second press or a resend makes one import. */
  apply: async (id: string, body: unknown, key: string): Promise<Applied> => {
    const a = record(
      await api.post(`${BASE}/imports/${encodeURIComponent(id)}/apply`, body, {
        idempotencyKey: key,
      }),
    );
    return { import: text(a.import), state: text(a.state), flow: text(a.flow) };
  },
};

/** A refusal in words: the problem's own detail without its reason, else the client's words. */
export function say(error: unknown): string {
  if (error instanceof ApiProblem) return refusalDetail(error) || problemMessage(error);
  return problemMessage(error);
}
