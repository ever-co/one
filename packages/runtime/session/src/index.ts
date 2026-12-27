/**
 * The signed-in account and the active workspace, as reactive state.
 *
 * The active workspace lives in the server-side session, so URLs stay workspace-free and stable
 * (rule R11): `/projects/:id` means "in the active workspace". Switching posts to the API and every
 * query refetches.
 */
import { api, onUnauthenticated } from "@ever-one/api-client";
import { createResource, createRoot } from "solid-js";

export interface Account {
  id: string;
  email: string;
  name: string;
  avatar_url: string | null;
}

export interface WorkspaceSummary {
  id: string;
  name: string;
  slug: string;
  /** The member's role name (base or custom). */
  role: string;
  /** Whether this is the account's personal workspace. */
  personal: boolean;
}

/** The browser session behind `me` (spec 011): how it signed in, and what it may reach. */
export interface SessionInfo {
  /** `email`, a login provider id (`github`), or a team's own identity provider (`sso:<config>`). */
  method: string;
  /**
   * Set for a session that a team's identity provider created: it acts in that one team only, and
   * account-level pages refuse it. Absent for an account-wide session.
   */
  scope_workspace_id?: string | null;
}

export interface Me {
  account: Account;
  /** The active workspace, with the permissions the member holds in it. */
  workspace: WorkspaceSummary & {
    permissions: string[];
    sso_provider: string | null;
    /** Members must hold a second factor (spec 044); absent on older servers. */
    require_second_factor?: boolean;
  };
  /** The account's workspaces; a team-SSO session lists only its one team. */
  workspaces: WorkspaceSummary[];
  /** Whether this request authenticated with an API key rather than a browser session. */
  via_api_key: boolean;
  /** The browser session (absent for an API key). */
  session?: SessionInfo;
}

async function fetchMe(): Promise<Me | null> {
  try {
    return await api.get<Me>("/v1/auth/me");
  } catch (error) {
    const status = (error as { status?: number }).status;
    if (status === 401 || status === 404) return null;
    throw error;
  }
}

const state = createRoot(() => {
  const [me, { refetch, mutate }] = createResource(fetchMe);
  return { me, refetch, mutate };
});

onUnauthenticated(() => {
  state.mutate(null);
});

/** The current account, `null` when signed out, `undefined` while loading. */
export const me = state.me;

/** Re-reads the session (after sign-in, sign-out, a workspace switch). */
export function refreshSession(): Promise<Me | null | undefined> {
  return Promise.resolve(state.refetch());
}

/** The browser session behind `me`: its sign-in method and scope. `null` when unknown. */
export function session(): SessionInfo | null {
  return state.me()?.session ?? null;
}

/**
 * The one team a team-SSO session is bound to, or `null` for an account-wide session. The shell
 * hides account settings, the team switcher and "New team" while it is set; the API refuses them.
 */
export function scopedWorkspace(): string | null {
  return state.me()?.session?.scope_workspace_id || null;
}

/** Whether the member holds `permission` in the active workspace. UI only; the API decides. */
export function can(permission: string): boolean {
  const current = state.me();
  return current?.workspace.permissions.includes(permission) ?? false;
}

/** Makes another workspace active. */
export async function switchWorkspace(workspaceId: string): Promise<void> {
  await api.post("/v1/teams/switch", { workspace_id: workspaceId });
  await refreshSession();
}

/** Ends the session. */
export async function signOut(): Promise<void> {
  try {
    await api.post("/v1/auth/sign-out");
  } finally {
    state.mutate(null);
    window.location.assign("/sign-in");
  }
}
