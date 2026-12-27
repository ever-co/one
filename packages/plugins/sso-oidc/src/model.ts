/**
 * Single sign-on's pure rules (spec 011): the API shapes, the setup wizard's state, the start
 * URLs, and the gate's choice between linking a signed-in account and a plain sign-in. No Solid,
 * no DOM — `node --test` runs `model.test.mjs` against this file as it is.
 */

// ── the API (`/v1/sso-oidc`) ────────────────────────────────────────────────

export type TokenAuth = "client_secret_basic" | "client_secret_post" | "none";
export type ConfigStatus = "draft" | "active" | "disabled";
export type EmailTrust = "claim" | "domain";
export type DomainStatus = "pending" | "verified" | "failed";

/** A team's identity provider. The client secret is write-only: only `has_secret` comes back. */
export interface Config {
  id: string;
  label: string;
  issuer: string;
  client_id: string;
  has_secret: boolean;
  token_auth: TokenAuth;
  status: ConfigStatus;
  /** The role a just-in-time member gets; `null` = invitations only. */
  jit_role: string | null;
  session_hours: number;
  email_trust: EmailTrust;
  metadata_checked_at: string | null;
  created_at: string;
}

/** An email domain the team proves by a DNS TXT record. */
export interface Domain {
  id: string;
  name: string;
  record_name: string;
  record_value: string;
  status: DomainStatus;
  verified_at: string | null;
  last_checked_at: string | null;
  /** When the domain was added (RFC 3339): a pending one is re-checked for 72 hours from then. */
  created_at: string;
}

/** `GET /v1/sso-oidc/teams/{team}`. */
export interface TeamSso {
  config: Config | null;
  /** The redirect URI to register at the IdP; it names the config, so it exists with the draft. */
  redirect_uri: string | null;
  domains: Domain[];
  /** Whether the team requires this provider now. */
  enforced: boolean;
  /** The team's requirement as it stands: `sso:<config>`, a login provider id, or `null`. */
  required: string | null;
  /** Members with a live binding to this provider. */
  linked: number;
  members: number;
  /**
   * Whether this browser session signed in with, or holds an unexpired proof of, the team's SSO
   * method: what turning the requirement on needs, so nobody locks themselves out.
   */
  session_satisfies: boolean;
}

/** `POST /v1/sso-oidc/teams/{team}` (201). */
export interface Created {
  id: string;
  redirect_uri: string;
}

/** `POST /v1/sso-oidc/teams/{team}/refresh`. */
export interface Refreshed {
  ok: boolean;
  reason?: string;
}

export type LinkedVia = "session" | "jit" | "invitation";

/** `GET /v1/sso-oidc/teams/{team}/identities`. */
export interface LinkedIdentity {
  account_id: string;
  name: string;
  /** `null` when the account has no address on file. */
  email: string | null;
  via: LinkedVia;
  linked_at: string;
  /** The member was removed or left: the binding stays, but signs nobody in until re-invited. */
  removed: boolean;
}

/**
 * `GET /v1/sso-oidc/required?team=…` (204 when the team requires nothing). Its URLs name no
 * `redirect`: the gate adds the page the person is on (`gateTarget`), so they come back to it.
 */
export interface Required {
  method: string;
  kind: "workspace" | "installation";
  label: string;
  satisfied: boolean;
  start_url: string;
  connect_url: string;
}

/** `GET /v1/sso-oidc/mine`: the team IdPs that can sign this account in. */
export interface MyLink {
  config_id: string;
  workspace_id: string;
  team_name: string;
  label: string;
  linked_at: string;
}

/** A team role, as `GET /v1/teams/{team}/roles` lists it. */
export interface Role {
  name: string;
  label: string | null;
  base: boolean;
}

export const API = "/v1/sso-oidc";

/** A path under the active team's settings (`/v1/sso-oidc/teams/current…`). */
export const teamPath = (suffix = "") => `${API}/teams/current${suffix}`;

/** The sign-in method a config stands for: what sessions, proofs and the requirement name. */
export const methodOf = (configId: string) => `sso:${configId}`;

/** Where the settings page lives; a link flow started there comes back to it. */
export const SETTINGS = "/settings/sso";

// ── redirects and start URLs ────────────────────────────────────────────────

/** Only same-site paths survive as a destination (mirrors the server's `safe_redirect`). */
export function safeRedirect(value: string | string[] | undefined | null): string {
  const raw = Array.isArray(value) ? value[0] : value;
  // Browsers drop tabs/newlines and read `\\` as `/`, so `/\t/evil` would become `//evil`.
  // biome-ignore lint/suspicious/noControlCharactersInRegex: matching control characters is the point
  if (!raw?.startsWith("/") || raw.startsWith("//") || /[\u0000-\u001f\u007f\\]/.test(raw)) {
    return "/";
  }
  return raw;
}

/**
 * `GET /v1/sso-oidc/start`: a full-page navigation to the IdP, never a fetch. One of `config`,
 * `team` or `email` picks the provider; `link` connects the signed-in account instead of
 * starting a new session.
 */
export function startUrl(params: {
  config?: string;
  team?: string;
  email?: string;
  redirect?: string;
  link?: boolean;
}): string {
  const query = new URLSearchParams();
  if (params.config) query.set("config", params.config);
  if (params.team) query.set("team", params.team);
  if (params.email) query.set("email", params.email);
  const redirect = safeRedirect(params.redirect);
  if (redirect !== "/") query.set("redirect", redirect);
  if (params.link) query.set("link", "1");
  return `${API}/start?${query}`;
}

/** `url` with `redirect` added, unless it already says where to come back to. */
export function withRedirect(url: string, redirect: string): string {
  const parsed = new URL(url, "http://ever.invalid");
  const back = safeRedirect(redirect);
  if (!parsed.searchParams.has("redirect") && back !== "/") {
    parsed.searchParams.set("redirect", back);
  }
  // A server-given absolute URL stays absolute; a path stays a path.
  return parsed.origin === "http://ever.invalid"
    ? parsed.pathname + parsed.search + parsed.hash
    : parsed.toString();
}

const EMAIL = /^[^\s@]+@[^\s@]+\.[^\s@]+$/;
const SLUG = /^[a-z0-9](?:[a-z0-9-]{0,62}[a-z0-9])?$/;

/**
 * `/sign-in/sso`: a work email (its verified domain finds the team) or the team's slug. The
 * same answer comes back for every miss, so the page cannot tell which teams use SSO.
 */
export function signInTarget(input: string, redirect: string): { url: string } | { error: string } {
  const text = input.trim();
  if (!text) return { error: "Enter your work email or your team's URL name." };
  if (text.includes("@")) {
    if (!EMAIL.test(text)) return { error: "That email address doesn't look right." };
    return { url: startUrl({ email: text, redirect }) };
  }
  const slug = text.toLowerCase();
  if (!SLUG.test(slug)) {
    return { error: "A team's URL name has letters, digits and dashes, like acme-inc." };
  }
  return { url: startUrl({ team: slug, redirect }) };
}

/**
 * What each `?error=` code the server sends back to `/sign-in/sso` says. The page shows only these
 * fixed sentences, never text from the URL: anyone can craft a link to the page.
 */
const SIGN_IN_ERRORS = new Map<string, string>([
  ["no-sso", "Single sign-on is not set up for that team or address."],
  ["not-member", "Your account is not a member of this team."],
  ["other-account", "This identity is already connected to another Ever account."],
  ["already-linked", "Your account is already connected to another identity at this provider."],
  [
    "address-owned",
    "An account already uses this address. Sign in your usual way, then connect single sign-on.",
  ],
  ["ask-admin", "Ask a team admin to invite you."],
  ["untrusted", "Your identity provider did not confirm an address this team accepts."],
  ["removed", "You were removed from this team. Ask an admin to invite you again."],
  ["expired", "This sign-in expired or was already used. Please try again."],
  ["other-browser", "This sign-in started in another browser. Start again from this one."],
  ["link-other-session", "Finish connecting in the session you started from."],
  ["idp-error", "Your identity provider did not approve the sign-in."],
  ["idp-answer", "Your identity provider's answer did not check out. Please try again."],
  ["failed", "Sign-in failed. Please try again."],
  ["cross-site", "This sign-in was started from another site. Start it from Ever One."],
]);

/** What any other `?error=` says, an unknown code or an empty one. */
export const SIGN_IN_FAILED = "Single sign-on did not complete. Please try again.";

/**
 * The message for the `?error=` the server sends back to `/sign-in/sso`: `null` when there is none,
 * a fixed sentence per known code, and {@link SIGN_IN_FAILED} for anything else.
 */
export function signInError(raw: string | string[] | undefined | null): string | null {
  if (raw === undefined || raw === null) return null;
  const code = (Array.isArray(raw) ? raw[0] : raw)?.trim() ?? "";
  return SIGN_IN_ERRORS.get(code) ?? SIGN_IN_FAILED;
}

// ── the gate ────────────────────────────────────────────────────────────────

/** Just the parts of `me().session` the gate reads. */
export interface SessionLike {
  method: string;
  scope_workspace_id?: string | null;
}

/** Whether `session` is account-wide: signed in, and not bound to one team by a team's IdP. */
export function accountWide(session: SessionLike | null | undefined): boolean {
  return Boolean(session) && !session?.scope_workspace_id;
}

/**
 * Where "Continue with Acme SSO" goes. An account-wide session links (`link=1`, the
 * `connect_url`), so the person keeps their other teams and personal workspace; anyone else —
 * signed out, or in another team-scoped session — gets a plain start, which signs in to the team.
 */
export function gateTarget(
  required: Pick<Required, "start_url" | "connect_url">,
  session: SessionLike | null | undefined,
  redirect: string,
): string {
  return withRedirect(accountWide(session) ? required.connect_url : required.start_url, redirect);
}

export type ConnectStep =
  | { kind: "loading" }
  | { kind: "missing" }
  | { kind: "sign-in"; url: string }
  | { kind: "full-account" }
  | { kind: "link"; url: string };

/**
 * `/sso/connect?config=`: where an account that already exists finishes connecting (R4: "sign
 * in your usual way; Acme will then ask you to connect"). Signed out, it signs in first and comes
 * back here; signed in account-wide, it links; a team-scoped session cannot link.
 */
export function connectStep(input: {
  config: string | null | undefined;
  /** `me()`: `undefined` while loading, `null` signed out. */
  signedIn: boolean | undefined;
  session: SessionLike | null | undefined;
  redirect?: string;
}): ConnectStep {
  const config = input.config?.trim();
  if (!config) return { kind: "missing" };
  if (input.signedIn === undefined) return { kind: "loading" };
  if (!input.signedIn) {
    const back = new URLSearchParams({ config });
    const redirect = safeRedirect(input.redirect);
    if (redirect !== "/") back.set("redirect", redirect);
    return {
      kind: "sign-in",
      url: `/sign-in?redirect=${encodeURIComponent(`/sso/connect?${back}`)}`,
    };
  }
  if (input.session && !accountWide(input.session)) return { kind: "full-account" };
  return { kind: "link", url: startUrl({ config, redirect: input.redirect, link: true }) };
}

// ── the wizard ──────────────────────────────────────────────────────────────

/** The redirect URI to copy into the IdP: it names the config, so only once the draft exists. */
export function redirectUriShown(data: Pick<TeamSso, "config" | "redirect_uri">): string | null {
  return data.config && data.redirect_uri ? data.redirect_uri : null;
}

/** "Test and connect my account": a link flow through the config, back to the settings page. */
export function testUrl(config: Pick<Config, "id">): string {
  return startUrl({ config: config.id, redirect: SETTINGS, link: true });
}

export interface Enforcement {
  /** Whether the switch may be flipped (the server decides again). */
  canToggle: boolean;
  /** Why it cannot, in a sentence; `null` when it can. */
  reason: string | null;
}

/**
 * Whether the person may flip enforcement. Turning it off is always offered (the owner may
 * always, D8). Turning it on needs an active config and a session that already holds its method,
 * so nobody locks themselves out: the server's `session_satisfies` says this browser session
 * signed in with it, or holds an unexpired proof of it ("Test and connect" adds one to the session
 * it ran in). Being connected from another session is not enough.
 */
export function enforcement(input: {
  config: Pick<Config, "id" | "label" | "status"> | null;
  enforced: boolean;
  /** `TeamSso.session_satisfies`. */
  sessionSatisfies: boolean;
}): Enforcement {
  const config = input.config;
  if (!config) return { canToggle: false, reason: "Set up an identity provider first." };
  if (input.enforced) return { canToggle: true, reason: null };
  if (config.status === "disabled") {
    return { canToggle: false, reason: `${config.label} is disabled.` };
  }
  if (config.status !== "active") {
    return {
      canToggle: false,
      reason: `Test and connect your account first: ${config.label} becomes active once a sign-in through it works.`,
    };
  }
  if (!input.sessionSatisfies) {
    return {
      canToggle: false,
      reason: `Your session hasn't signed in with ${config.label} yet. Use Test and connect my account first, so you can't lock yourself out.`,
    };
  }
  return { canToggle: true, reason: null };
}

/** How many members have no binding yet: they see the gate on their next visit. */
export function unconnected(data: Pick<TeamSso, "members" | "linked">): number {
  return Math.max(0, data.members - data.linked);
}

/** "N members have not connected yet", or `null` when everyone has. */
export function unconnectedWarning(count: number): string | null {
  if (count <= 0) return null;
  return count === 1
    ? "1 member has not connected yet."
    : `${count} members have not connected yet.`;
}

// ── members: just-in-time provisioning ──────────────────────────────────────

/** Roles a just-in-time member may never get (D7). */
const NEVER_JIT = new Set(["owner", "admin"]);
/** The base roles JIT may use; custom roles are allowed too. */
const JIT_BASE = new Set(["viewer", "member"]);

function roleLabel(role: Pick<Role, "name" | "label">): string {
  return role.label || role.name.charAt(0).toUpperCase() + role.name.slice(1);
}

/**
 * The roles the JIT select offers: viewer, member and the team's custom roles — never owner or
 * admin. The current role stays listed even if the team no longer has it, so the select shows it.
 */
export function jitRoleOptions(
  roles: Role[] | null | undefined,
  current: string | null = null,
): { value: string; label: string }[] {
  const list = (roles ?? [])
    .filter((r) => !NEVER_JIT.has(r.name) && (JIT_BASE.has(r.name) || !r.base))
    .map((r) => ({ value: r.name, label: roleLabel(r) }));
  if (current && !NEVER_JIT.has(current) && !list.some((o) => o.value === current)) {
    list.push({ value: current, label: roleLabel({ name: current, label: null }) });
  }
  return list;
}

/** The role JIT starts with when switched on: member when the team has it. */
export function defaultJitRole(options: { value: string }[]): string | null {
  return options.find((o) => o.value === "member")?.value ?? options[0]?.value ?? null;
}

/** Who a connected identity is, in a sentence: the name, else the address, else the account id. */
export function identityName(
  identity: Pick<LinkedIdentity, "account_id" | "name" | "email">,
): string {
  return identity.name?.trim() || identity.email?.trim() || identity.account_id;
}

export function viaLabel(via: LinkedVia | string): string {
  if (via === "jit") return "Joined by SSO";
  if (via === "invitation") return "Invited";
  if (via === "session") return "Connected";
  return via;
}

// ── the identity provider ───────────────────────────────────────────────────

export const TOKEN_AUTH: { value: TokenAuth; label: string }[] = [
  { value: "client_secret_basic", label: "Client secret, HTTP Basic (most IdPs)" },
  { value: "client_secret_post", label: "Client secret, in the form" },
  { value: "none", label: "None (public client, PKCE only)" },
];

export function tokenAuthLabel(value: TokenAuth | string): string {
  return TOKEN_AUTH.find((t) => t.value === value)?.label ?? value;
}

const LOCAL_HOSTS = new Set(["localhost", "127.0.0.1", "[::1]"]);

/**
 * What is wrong with an issuer URL, or `null`: https (http only on this machine), a host, no
 * credentials, query or fragment, at most 2,048 bytes. The server checks the same, then refuses
 * private addresses and an issuer its discovery document does not name exactly.
 */
export function issuerError(raw: string): string | null {
  const text = raw.trim();
  if (!text) return "Enter your identity provider's issuer URL.";
  if (text.length > 2048) return "That URL is too long.";
  let url: URL;
  try {
    url = new URL(text);
  } catch {
    return "That is not a URL. It starts with https://.";
  }
  if (url.protocol === "http:") {
    if (!LOCAL_HOSTS.has(url.hostname)) return "Use https:// (http is only for localhost).";
  } else if (url.protocol !== "https:") {
    return "Use an https:// URL.";
  }
  if (!url.hostname) return "That URL has no host.";
  if (url.username || url.password) return "Credentials don't belong in the issuer URL.";
  if (url.search || url.hash) return "An issuer URL has no query or fragment.";
  return null;
}

/** Session lifetime in hours: a whole number from 1 to 720 (30 days). */
export function sessionHoursError(value: number): string | null {
  if (!Number.isInteger(value) || value < 1 || value > 720) {
    return "Enter a whole number of hours from 1 to 720.";
  }
  return null;
}

export type Tone = "neutral" | "primary" | "success" | "warning" | "danger" | "info";

export function statusView(status: ConfigStatus | string): { label: string; tone: Tone } {
  if (status === "active") return { label: "Active", tone: "success" };
  if (status === "draft") return { label: "Draft", tone: "warning" };
  if (status === "disabled") return { label: "Disabled", tone: "danger" };
  return { label: status || "Unknown", tone: "neutral" };
}

// ── domains ─────────────────────────────────────────────────────────────────

/** A domain as the server stores it: trimmed, lower-case, no trailing dot. */
export function normalizeDomain(raw: string): string {
  return raw.trim().toLowerCase().replace(/\.$/, "");
}

const LABEL = /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/;

/**
 * What is wrong with an email domain, or `null`. The server also refuses public suffixes,
 * platform zones and names another team has verified.
 */
export function domainNameError(raw: string): string | null {
  const name = normalizeDomain(raw);
  if (!name) return "Enter a domain, like acme.com.";
  if (name.includes("@")) return "Enter the domain only, without the part before @.";
  if (name.includes("/") || name.includes(":")) return "Enter the domain only, like acme.com.";
  if (name.includes("*")) return "Wildcards aren't allowed: add each domain on its own.";
  if (/^[0-9.]+$/.test(name)) return "Enter a domain name, not an IP address.";
  if (name.length > 253) return "That domain is too long.";
  const labels = name.split(".");
  if (labels.length < 2 || !labels.every((l) => LABEL.test(l))) {
    return "That doesn't look like a domain, like acme.com.";
  }
  return null;
}

export function domainView(status: DomainStatus | string): { label: string; tone: Tone } {
  if (status === "verified") return { label: "Verified", tone: "success" };
  if (status === "pending") return { label: "Pending", tone: "info" };
  if (status === "failed") return { label: "Failed", tone: "danger" };
  return { label: status || "Unknown", tone: "neutral" };
}

const MINUTE = 60_000;

/** How long the server keeps re-checking a pending domain by itself, from when it was added. */
export const PENDING_CHECK_WINDOW = 72 * 60 * MINUTE;

export type DomainCheck =
  /** The server checks the record by itself, next at about `at`. */
  | { kind: "next"; at: Date }
  /** Pending for longer than the server re-checks it: only Verify checks it now. */
  | { kind: "stopped" }
  /** A failed name waits for Verify. */
  | { kind: "none" };

/**
 * When the server checks the record next (D4): pending names every 5 minutes, for 72 hours after
 * `created_at`, and verified names daily. After those 72 hours a pending name is no longer checked
 * by itself, and a failed one never is: both wait for Verify.
 */
export function nextCheck(
  domain: Pick<Domain, "status" | "last_checked_at" | "created_at">,
  now: Date = new Date(),
): DomainCheck {
  const every =
    domain.status === "pending" ? 5 * MINUTE : domain.status === "verified" ? 1440 * MINUTE : 0;
  if (!every) return { kind: "none" };
  const last = domain.last_checked_at ? Date.parse(domain.last_checked_at) : Number.NaN;
  const at = Number.isNaN(last) ? now.getTime() : Math.max(last + every, now.getTime());
  if (domain.status === "pending") {
    const added = Date.parse(domain.created_at);
    // A check due once the window has closed never comes.
    if (!Number.isNaN(added) && at >= added + PENDING_CHECK_WINDOW) return { kind: "stopped" };
  }
  return { kind: "next", at: new Date(at) };
}
