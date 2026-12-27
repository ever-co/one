/**
 * What a failed request means for the screen. Every load ends in exactly one of: the data, an
 * empty state (the page's own), or one of these problems. A refusal (a 4xx the API explains) never
 * reads as "can't connect"; only 502/503/424 and an unreachable server do.
 *
 * Plugins import these from `@ever-one/plugin-sdk`. They live in the API client, next to
 * {@link ApiProblem}, so the UI kit's problem states can use them without depending on the session.
 */

/** The problem kind of a 403 that a team's sign-in requirement answers (`urn:ever-one:sso-required`). */
export const SSO_REQUIRED = "sso-required";

/**
 * The problem kind of a 403 that a team requiring a second factor answers a person without one
 * (`urn:ever-one:second-factor-required`, spec 044 decision 26a).
 */
export const SECOND_FACTOR_REQUIRED = "second-factor-required";

/** An RFC 9457 problem from the API. */
export class ApiProblem extends Error {
  readonly status: number;
  readonly kind: string;
  readonly detail: string;

  constructor(status: number, kind: string, title: string, detail: string) {
    super(detail || title);
    this.name = "ApiProblem";
    this.status = status;
    this.kind = kind;
    this.detail = detail;
  }

  /** True for "not configured" (a provider plugin without credentials) — show an honest state. */
  get notConfigured(): boolean {
    return this.kind === "not-configured";
  }

  /** True when the request needs a signed-in user. */
  get unauthenticated(): boolean {
    return this.status === 401;
  }

  /**
   * True when the team requires a sign-in method this session has not used (spec 011): the
   * detail names the method (`sso:<config>` or a login provider id). The shell's gate offers it.
   */
  get ssoRequired(): boolean {
    return this.status === 403 && this.kind === SSO_REQUIRED;
  }

  /**
   * True when the team requires a second factor and this account holds none (spec 044): only
   * the account's own enrolment is reachable. The shell's gate offers it.
   */
  get secondFactorRequired(): boolean {
    return this.status === 403 && this.kind === SECOND_FACTOR_REQUIRED;
  }
}

/** The method a team requires, when `error` is its `sso-required` refusal; otherwise `null`. */
export function ssoRequiredMethod(error: unknown): string | null {
  return error instanceof ApiProblem && error.ssoRequired ? error.detail : null;
}

export type Problem =
  | "sso-required"
  | "second-factor-required"
  | "forbidden"
  | "not-found"
  | "not-configured"
  | "unavailable"
  | "refused"
  | "failed";

/** Which screen state an error belongs to. */
export function classifyProblem(error: unknown): Problem {
  if (error instanceof ApiProblem) {
    if (error.ssoRequired) return "sso-required";
    if (error.secondFactorRequired) return "second-factor-required";
    if (error.status === 403) return "forbidden";
    if (error.status === 404) return "not-found";
    if (error.notConfigured) return "not-configured";
    if (error.status === 502 || error.status === 503 || error.status === 424) return "unavailable";
    if (error.status >= 400 && error.status < 500) return "refused";
    return "failed";
  }
  // `fetch` rejects with a TypeError only when the server could not be reached at all.
  return error instanceof TypeError ? "unavailable" : "failed";
}

/** The typed refusal code at the start of an API detail (`still-attached: …`). */
export function refusalCode(error: unknown): string | null {
  const detail = error instanceof ApiProblem ? error.detail : "";
  return detail.match(/^([a-z]+(?:-[a-z]+)+):/)?.[1] ?? null;
}

/** A human sentence for an error, without the refusal code prefix. */
export function problemMessage(error: unknown): string {
  if (error instanceof ApiProblem) {
    const text = (error.detail || error.message).replace(/^[a-z]+(?:-[a-z]+)+:\s*/, "").trim();
    const sentence = text.charAt(0).toUpperCase() + text.slice(1);
    return /[.!?]$/.test(sentence) ? sentence : `${sentence}.`;
  }
  if (error instanceof TypeError) return "Ever One could not be reached.";
  return String(error);
}
