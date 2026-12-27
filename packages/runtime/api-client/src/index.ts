/**
 * The Ever One API client. Same-origin `fetch`, JSON in and out, and RFC 9457 problems turned into
 * an {@link ApiProblem} so callers branch on `status`/`kind` rather than parsing bodies.
 *
 * Mutating requests carry the CSRF token from the `one_csrf` cookie (double-submit) and, when the
 * caller supplies one, an `Idempotency-Key` so a retried click never acts twice.
 */

import { ApiProblem } from "./problem";

export {
  ApiProblem,
  classifyProblem,
  type Problem,
  problemMessage,
  refusalCode,
  SECOND_FACTOR_REQUIRED,
  SSO_REQUIRED,
  ssoRequiredMethod,
} from "./problem";

export interface RequestOptions {
  body?: unknown;
  /** An idempotency key for retried mutations. */
  idempotencyKey?: string;
  signal?: AbortSignal;
  headers?: Record<string, string>;
  /** Lets the request outlive the page (analytics flushed on `pagehide`); bodies up to 64 KiB. */
  keepalive?: boolean;
}

function csrfToken(): string | undefined {
  if (typeof document === "undefined") return undefined;
  const match = document.cookie.match(/(?:^|;\s*)one_csrf=([^;]+)/);
  return match?.[1] ? decodeURIComponent(match[1]) : undefined;
}

let base = "";

/** Overrides the API origin (tests, or a CLI-style client). Default: same origin. */
export function setBaseUrl(url: string): void {
  base = url.replace(/\/$/, "");
}

const unauthenticatedListeners = new Set<() => void>();

/** Called whenever any request comes back 401 (the session ended elsewhere). */
export function onUnauthenticated(listener: () => void): () => void {
  unauthenticatedListeners.add(listener);
  return () => unauthenticatedListeners.delete(listener);
}

const ssoRequiredListeners = new Set<(method: string) => void>();

/**
 * Called whenever any request comes back 403 `sso-required`: the active team requires a sign-in
 * method (`sso:<config>` or a login provider id) this session has not used. The shell's gate
 * listens, and replaces the page with a way to satisfy it.
 */
export function onSsoRequired(listener: (method: string) => void): () => void {
  ssoRequiredListeners.add(listener);
  return () => ssoRequiredListeners.delete(listener);
}

const secondFactorListeners = new Set<() => void>();

/**
 * Called whenever any request comes back 403 `second-factor-required`: the active team requires
 * a second factor and this account holds none (spec 044). The shell's gate listens, and replaces
 * the page with the way to add one.
 */
export function onSecondFactorRequired(listener: () => void): () => void {
  secondFactorListeners.add(listener);
  return () => secondFactorListeners.delete(listener);
}

export async function request<T>(
  method: string,
  path: string,
  options: RequestOptions = {},
): Promise<T> {
  const headers: Record<string, string> = { accept: "application/json", ...options.headers };
  if (options.body !== undefined) headers["content-type"] = "application/json";
  if (method !== "GET" && method !== "HEAD") {
    const token = csrfToken();
    if (token) headers["x-one-csrf"] = token;
    if (options.idempotencyKey) headers["idempotency-key"] = options.idempotencyKey;
  }
  const response = await fetch(base + path, {
    method,
    headers,
    credentials: "same-origin",
    body: options.body === undefined ? undefined : JSON.stringify(options.body),
    signal: options.signal,
    keepalive: options.keepalive,
  });
  if (response.status === 204) return undefined as T;
  const type = response.headers.get("content-type") ?? "";
  const payload: unknown = type.includes("json") ? await response.json() : await response.text();
  if (!response.ok) {
    const problem = (typeof payload === "object" && payload !== null ? payload : {}) as {
      type?: string;
      title?: string;
      detail?: string;
    };
    const kind = problem.type?.replace(/^urn:ever-one:/, "") ?? "unknown";
    if (response.status === 401) for (const listener of unauthenticatedListeners) listener();
    const error = new ApiProblem(
      response.status,
      kind,
      problem.title ?? response.statusText,
      problem.detail ?? (typeof payload === "string" ? payload : ""),
    );
    if (error.ssoRequired) for (const listener of ssoRequiredListeners) listener(error.detail);
    if (error.secondFactorRequired) for (const listener of secondFactorListeners) listener();
    throw error;
  }
  return payload as T;
}

export const api = {
  get: <T>(path: string, options?: RequestOptions) => request<T>("GET", path, options),
  post: <T>(path: string, body?: unknown, options?: RequestOptions) =>
    request<T>("POST", path, { ...options, body }),
  put: <T>(path: string, body?: unknown, options?: RequestOptions) =>
    request<T>("PUT", path, { ...options, body }),
  patch: <T>(path: string, body?: unknown, options?: RequestOptions) =>
    request<T>("PATCH", path, { ...options, body }),
  delete: <T>(path: string, options?: RequestOptions) => request<T>("DELETE", path, options),
};

/** A fresh idempotency key. */
export function idempotencyKey(): string {
  return crypto.randomUUID();
}
