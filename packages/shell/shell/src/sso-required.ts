/**
 * The gate's pure choices (spec 011 §1.8, "The gate"). The shell cannot import the `sso-oidc`
 * plugin, so these mirror its `model.ts`, and stay small: the server names the URLs.
 */

/**
 * `GET /v1/sso-oidc/required?team=current` (204 when the team requires nothing). Its URLs name no
 * `redirect`: the gate adds the page the person is on (`gateTarget`), so they come back to it.
 */
export interface Requirement {
  /** `sso:<config>` for a team's own IdP, or an installation-wide login provider id. */
  method: string;
  kind: "workspace" | "installation";
  label: string;
  /** Whether this session already satisfies it. */
  satisfied: boolean;
  /** A plain start: signs in to the team (a team-scoped session). */
  start_url: string;
  /** A link flow (`link=1`): proves the method on the account-wide session it runs in. */
  connect_url: string;
}

/** The parts of `me().session` the gate reads. */
export interface SessionLike {
  method: string;
  scope_workspace_id?: string | null;
}

/** Only same-site paths survive as a destination (mirrors the server's `safe_redirect`). */
export function safeRedirect(raw: string | null | undefined): string {
  // Browsers drop tabs/newlines and read `\\` as `/`, so `/\t/evil` would become `//evil`.
  // biome-ignore lint/suspicious/noControlCharactersInRegex: matching control characters is the point
  if (!raw?.startsWith("/") || raw.startsWith("//") || /[\u0000-\u001f\u007f\\]/.test(raw)) {
    return "/";
  }
  return raw;
}

/** `url` with `redirect` added, unless it already says where to come back to. */
export function withRedirect(url: string, redirect: string): string {
  const parsed = new URL(url, "http://ever.invalid");
  const back = safeRedirect(redirect);
  if (!parsed.searchParams.has("redirect") && back !== "/") {
    parsed.searchParams.set("redirect", back);
  }
  return parsed.origin === "http://ever.invalid"
    ? parsed.pathname + parsed.search + parsed.hash
    : parsed.toString();
}

/** Whether `session` is account-wide: signed in, and not bound to one team by its IdP. */
export function accountWide(session: SessionLike | null | undefined): boolean {
  return Boolean(session) && !session?.scope_workspace_id;
}

/**
 * Where "Continue with Acme SSO" goes: an account-wide session links, so the person keeps their
 * other teams and personal workspace; anyone else (signed out, another team's scoped session)
 * gets a plain start, which signs in to this team.
 */
export function gateTarget(
  required: Pick<Requirement, "start_url" | "connect_url">,
  session: SessionLike | null | undefined,
  redirect: string,
): string {
  return withRedirect(accountWide(session) ? required.connect_url : required.start_url, redirect);
}

/**
 * The requirement when `/v1/sso-oidc/required` cannot say (a server built without single
 * sign-on): an installation-wide provider still links through its own start route. A team's own
 * IdP (`sso:…`) has no such route, so `null`.
 */
export function fallbackRequirement(method: string): Requirement | null {
  if (!method || method.startsWith("sso:") || !/^[a-z0-9][a-z0-9_-]*$/.test(method)) return null;
  const start = `/v1/auth/oauth/${encodeURIComponent(method)}/start`;
  return {
    method,
    kind: "installation",
    label: method.charAt(0).toUpperCase() + method.slice(1),
    satisfied: false,
    start_url: start,
    connect_url: `${start}?link=1`,
  };
}
