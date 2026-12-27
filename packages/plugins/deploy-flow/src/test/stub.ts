// The stubbed API the plugin's component tests run on: a `fetch` that answers from handlers keyed
// by method and path, every request recorded, and an `EventSource` a test opens, closes and sends
// on. The session asks `/v1/auth/me` as soon as it loads, so a test file imports this module first.

export interface Call {
  method: string;
  path: string;
  /** The body as sent (parsed JSON), and as the text that went on the wire. */
  body: unknown;
  raw: string;
  /** The request's headers, lower-cased names. */
  headers: Record<string, string>;
}

export type Handler = (call: Call) => unknown;

/** An answer with a status of its own (a problem, a 202). */
export class Answer {
  constructor(
    readonly status: number,
    readonly body?: unknown,
  ) {}
}

/** A problem document as the deploy-flow plugin answers it (`reason` with dashes is its kind). */
export function problem(
  status: number,
  reason: string,
  detail: string,
  extra: Record<string, unknown> = {},
): Answer {
  return new Answer(status, {
    type: `urn:ever-one:${reason.replace(/_/g, "-")}`,
    title: reason,
    status,
    detail: `${reason}: ${detail}`,
    reason,
    ...extra,
  });
}

/** A request that never reaches the server (the network dropped it). */
export const UNREACHABLE = Symbol("unreachable");

export const routes = new Map<string, Handler | unknown>();
export const calls: Call[] = [];

/** The signed-in member, with the permissions a test gives them. */
export function signedIn(permissions: string[], account = "acc_1") {
  return {
    account: { id: account, email: "ana@example.com", name: "Ana", avatar_url: null },
    workspace: {
      id: "ws_1",
      name: "Acme",
      slug: "acme",
      role: "admin",
      personal: false,
      permissions,
      sso_provider: null,
    },
    workspaces: [],
    via_api_key: false,
  };
}

routes.set("GET /v1/auth/me", signedIn(["deploy-flow:read", "deploy-flow:create"]));

const json = (status: number, body: unknown) =>
  new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": status < 400 ? "application/json" : "application/problem+json" },
  });

globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
  const url = new URL(String(input), "http://localhost");
  const method = (init?.method ?? "GET").toUpperCase();
  const raw = typeof init?.body === "string" ? init.body : "";
  const body = raw ? JSON.parse(raw) : undefined;
  const headers: Record<string, string> = {};
  for (const [name, value] of Object.entries((init?.headers ?? {}) as Record<string, string>)) {
    headers[name.toLowerCase()] = value;
  }
  const call: Call = { method, path: url.pathname + url.search, body, raw, headers };
  calls.push(call);
  const handler =
    routes.get(`${method} ${url.pathname}${url.search}`) ?? routes.get(`${method} ${url.pathname}`);
  // An answer may be a promise: the request waits for it (a retry still in flight, say).
  const answer = await (typeof handler === "function" ? (handler as Handler)(call) : handler);
  if (answer === UNREACHABLE) throw new TypeError("Failed to fetch");
  if (answer === undefined) {
    return json(404, { type: "urn:ever-one:not-found", title: "Not found", status: 404 });
  }
  if (answer instanceof Answer) return json(answer.status, answer.body ?? {});
  return json(200, answer);
}) as typeof fetch;

// Live queries open an EventSource; nothing streams in a test unless the test opens it and sends.
type Listener = (event: { data: string }) => void;
const opened = new Set<StubEventSource>();
class StubEventSource {
  static readonly CONNECTING = 0;
  static readonly OPEN = 1;
  static readonly CLOSED = 2;
  onopen: (() => void) | null = null;
  onmessage = null;
  onerror: (() => void) | null = null;
  readyState = 0;
  readonly heard: Listener[] = [];
  constructor() {
    opened.add(this);
  }
  addEventListener(type: string, listener: Listener) {
    if (type === "message") this.heard.push(listener);
  }
  removeEventListener() {}
  close() {
    this.readyState = 2;
    opened.delete(this);
  }
}
(globalThis as unknown as { EventSource: unknown }).EventSource = StubEventSource;

/** The stream connects: the page is live. Answers how many streams opened. */
export function openStream(): number {
  for (const source of opened) {
    source.readyState = 1;
    source.onopen?.();
  }
  return opened.size;
}

/** The stream drops and stays down: the page is offline. */
export function closeStream(): void {
  for (const source of [...opened]) {
    source.readyState = 2;
    source.onerror?.();
  }
}

/** How many listeners the open streams have (the page's stream opens 50 ms after it subscribes). */
export function listening(): number {
  let heard = 0;
  for (const source of opened) heard += source.heard.length;
  return heard;
}

/**
 * One event on a live topic, as the server streams it: the live queries following the topic read
 * again. Answers how many listeners heard it (none before the page's stream has opened).
 */
export function live(topic: string): number {
  const data = JSON.stringify({ id: "test", seq: 0, topic, type: "test", ts: "", data: null });
  let heard = 0;
  for (const source of opened) {
    for (const listener of source.heard) {
      listener({ data });
      heard += 1;
    }
  }
  return heard;
}
Element.prototype.scrollTo ??= () => {};
Element.prototype.scrollIntoView ??= () => {};
