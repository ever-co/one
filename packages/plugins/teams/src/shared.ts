import { ApiProblem } from "@ever-one/plugin-sdk";
import { toast } from "@ever-one/ui";

export interface Team {
  id: string;
  name: string;
  slug: string;
  role: string;
  personal: boolean;
  sso_provider: string | null;
  /** Members must hold a second factor (spec 044 decision 26a); absent on older servers. */
  require_second_factor?: boolean;
  active: boolean;
  permissions: string[];
  members: number;
}

export interface Member {
  account_id: string;
  email: string;
  name: string;
  avatar_url: string | null;
  role: string;
  joined_at: string;
}

export interface Invitation {
  id: string;
  email: string;
  role: string;
  created_at: string;
  expires_at?: string;
}

export interface Role {
  name: string;
  label: string | null;
  base: boolean;
  permissions: string[];
}

export interface Roles {
  roles: Role[];
  catalog: string[];
}

export interface AuditEntry {
  id: string;
  at: string;
  actor: { kind?: string; account?: string } | string;
  action: string;
  target: string | null;
  data: Record<string, unknown>;
}

export function message(error: unknown): string {
  return error instanceof ApiProblem ? error.detail || error.message : String(error);
}

export async function act(label: string, run: () => Promise<unknown>): Promise<boolean> {
  try {
    await run();
    return true;
  } catch (error) {
    toast(label, { description: message(error), tone: "danger" });
    return false;
  }
}

export const teamPath = (suffix = "") => `/v1/teams/current${suffix}`;
