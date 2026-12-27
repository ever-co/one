/**
 * The webhooks page's pure rules: the API shapes, endpoint URL checks and status labels. No
 * Solid, no DOM — `node --test` runs `model.test.mjs` against this file as it is.
 */

// ── the API ─────────────────────────────────────────────────────────────────

export interface Endpoint {
  id: string;
  url: string;
  description: string;
  /** Empty: every event, including ones added later. */
  event_types: string[];
  enabled: boolean;
  disabled_reason: string | null;
  failing_since: string | null;
  created_at: string;
}

export interface EventType {
  type: string;
  description: string;
  fields: string[];
}

/** `POST /v1/webhooks` (201) and `POST /v1/webhooks/<id>/rotate`: the secret, shown once. */
export interface Secret {
  id?: string;
  secret: string;
}

export type DeliveryStatus = "pending" | "succeeded" | "failed";

export interface Delivery {
  id: string;
  message_id: string;
  event_type: string;
  status: DeliveryStatus | string;
  attempts: number;
  response_status: number | null;
  response: string | null;
  error: string | null;
  last_attempt_at: string | null;
  next_attempt_at: string | null;
  created_at: string | null;
}

/** The Standard Webhooks headers every request carries. */
export const SIGNATURE_HEADERS = [
  {
    name: "webhook-id",
    description: "The message's id; the same on every retry, so drop repeats.",
  },
  { name: "webhook-timestamp", description: "When it was sent, in seconds since the epoch." },
  {
    name: "webhook-signature",
    description: "v1, then the base64 HMAC-SHA256 of id.timestamp.body under the secret.",
  },
] as const;

// ── endpoint URLs ───────────────────────────────────────────────────────────

const LOCAL_HOSTS = new Set(["localhost", "127.0.0.1", "[::1]"]);

/**
 * What is wrong with an endpoint URL, or `null`: it is https (http only on this machine, for
 * development), names a host, and carries no credentials (the signing secret proves the sender).
 * The server checks the same, and refuses private addresses on top.
 */
export function endpointUrlError(raw: string): string | null {
  const text = raw.trim();
  if (!text) return "Enter the URL that receives the webhooks.";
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
  if (url.username || url.password) {
    return "Credentials don't belong in the URL; the signing secret proves the sender.";
  }
  return null;
}

// ── labels ──────────────────────────────────────────────────────────────────

export type Tone = "neutral" | "primary" | "success" | "warning" | "danger" | "info";

/** An endpoint's health: active, failing (still retried) or disabled (with why). */
export function health(endpoint: Pick<Endpoint, "enabled" | "failing_since" | "disabled_reason">): {
  label: string;
  tone: Tone;
} {
  if (!endpoint.enabled) return { label: "Disabled", tone: "danger" };
  if (endpoint.failing_since) return { label: "Failing", tone: "warning" };
  return { label: "Active", tone: "success" };
}

export function deliveryView(status: unknown): { label: string; tone: Tone } {
  if (status === "succeeded") return { label: "Delivered", tone: "success" };
  if (status === "failed") return { label: "Failed", tone: "danger" };
  if (status === "pending") return { label: "Pending", tone: "info" };
  return { label: typeof status === "string" && status ? status : "Unknown", tone: "neutral" };
}

/** A finished delivery can be sent again; a pending one is already queued. */
export function retryable(delivery: Pick<Delivery, "status">): boolean {
  return delivery.status !== "pending";
}

/** "All events", or the count and the first few. */
export function eventsSummary(types: string[] | null | undefined): string {
  const list = types ?? [];
  if (list.length === 0) return "All events";
  if (list.length <= 2) return list.join(", ");
  return `${list.slice(0, 2).join(", ")} and ${list.length - 2} more`;
}

/** Event types grouped by what they are about (`deployment.created` → `deployment`). */
export function groupEventTypes<T extends { type: string }>(types: T[]): [string, T[]][] {
  const groups = new Map<string, T[]>();
  for (const t of types) {
    const group = t.type.split(".", 1)[0] || "other";
    const list = groups.get(group);
    if (list) list.push(t);
    else groups.set(group, [t]);
  }
  return [...groups.entries()];
}

/** `HTTP 200`, `HTTP 500`, or `No response` when the request never got one. */
export function responseText(delivery: Pick<Delivery, "response_status" | "attempts">): string {
  if (typeof delivery.response_status === "number") return `HTTP ${delivery.response_status}`;
  return delivery.attempts > 0 ? "No response" : "Not sent yet";
}
