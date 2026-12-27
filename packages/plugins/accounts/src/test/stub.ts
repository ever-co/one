// The stubbed API the plugin's component tests run on: a `fetch` that answers from handlers keyed
// by method and path, every request recorded, and a quiet `EventSource` a test sends events on.
// The session asks `/v1/auth/me` as soon as it loads, so a test file imports this module first.

export interface Call {
  method: string;
  path: string;
  /** The body as sent (parsed JSON), and the text that went on the wire. */
  body: unknown;
  raw: string;
  /** The request's headers, lower-cased names. */
  headers: Record<string, string>;
}

export type Handler = (call: Call) => unknown;

/** An answer with a status of its own (a problem, a 201). */
export class Answer {
  constructor(
    readonly status: number,
    readonly body?: unknown,
  ) {}
}

/** A problem document as the accounts plugin answers it: the detail starts with its reason. */
export function problem(status: number, reason: string, detail: string): Answer {
  return new Answer(status, {
    type: `urn:ever-one:${reason.replace(/_/g, "-")}`,
    title: reason,
    status,
    detail: `${reason}: ${detail}`,
    reason,
    retryable: status >= 500 || status === 429,
  });
}

export const routes = new Map<string, Handler | unknown>();
export const calls: Call[] = [];

/** The signed-in member, with the permissions a test gives them. */
export function signedIn(permissions: string[]) {
  return {
    account: { id: "acc_1", email: "ana@example.com", name: "Ana", avatar_url: null },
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

routes.set("GET /v1/auth/me", signedIn(["accounts:read"]));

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
  // A handler may answer later (a promise), to hold a request in flight.
  const answer = await (typeof handler === "function" ? (handler as Handler)(call) : handler);
  if (answer === undefined) {
    return json(404, { type: "urn:ever-one:not-found", title: "Not found", status: 404 });
  }
  if (answer instanceof Answer) return json(answer.status, answer.body ?? {});
  return json(200, answer);
}) as typeof fetch;

// Live queries open an EventSource; nothing streams in a test unless the test calls `live`.
type Listener = (event: { data: string }) => void;
const opened = new Set<QuietEventSource>();

/** Whether the signed-in member may follow `topic` (`<plugin>:<workspace>` needs `<plugin>:read`). */
function mayFollow(topic: string): boolean {
  const me = routes.get("GET /v1/auth/me") as ReturnType<typeof signedIn> | undefined;
  const held = me?.workspace.permissions ?? [];
  const plugin = topic.split(":")[0] ?? "";
  return held.includes(`${plugin}:read`) || held.includes("*:read") || held.includes("*");
}

/**
 * A quiet stream, refused as the server refuses it (`/rt/sse`): one topic the member may not follow
 * refuses the whole stream, which then hears nothing.
 */
class QuietEventSource {
  onopen: (() => void) | null = null;
  onmessage = null;
  onerror: (() => void) | null = null;
  readyState = 0;
  readonly heard: Listener[] = [];
  readonly topics: string[];
  readonly refused: boolean;
  constructor(url: string) {
    const asked = new URL(url, "http://localhost").searchParams.get("topics") ?? "";
    this.topics = asked.split(",").filter(Boolean);
    this.refused = !this.topics.every(mayFollow);
    opened.add(this);
  }
  addEventListener(type: string, listener: Listener) {
    if (type === "message") this.heard.push(listener);
  }
  removeEventListener() {}
  close() {
    opened.delete(this);
  }
}
(globalThis as unknown as { EventSource: unknown }).EventSource = QuietEventSource;

/**
 * One event on a live topic, as the server streams it: the live queries following the topic read
 * again. Answers how many listeners heard it (none before the page's stream has opened).
 */
export function live(topic: string): number {
  const data = JSON.stringify({ id: "test", seq: 0, topic, type: "test", ts: "", data: null });
  let heard = 0;
  for (const source of opened) {
    if (source.refused) continue;
    for (const listener of source.heard) {
      listener({ data });
      heard += 1;
    }
  }
  return heard;
}

/**
 * The open streams fail, as a browser reports a connection it is about to try again: the stream's
 * state goes from connecting to offline, and it stays down. Answers how many failed.
 */
export function drop(): number {
  let dropped = 0;
  for (const source of opened) {
    if (!source.onerror) continue;
    source.onerror();
    dropped += 1;
  }
  return dropped;
}

/**
 * The open streams connect, as a browser reports a connection made: the stream's state goes live.
 * Answers how many connected.
 */
export function connect(): number {
  let connected = 0;
  for (const source of opened) {
    if (source.refused || !source.onopen) continue;
    source.onopen();
    connected += 1;
  }
  return connected;
}

/** The topics the open streams asked for, sorted (empty before the page's stream has opened). */
export const streamed = () => [...opened].flatMap((source) => source.topics).sort();

/**
 * Forgets the streams open now: `live`, `drop`, `connect` and `streamed` see only streams opened
 * after it. The realtime client re-opens its stream 50 ms after a page subscribes or unsubscribes,
 * so for that long after a page comes, the stream still open is the one the page before it had,
 * about to be replaced. A test that connects that one finds its own page's stream not live.
 */
export function forgetStreams(): void {
  opened.clear();
}

Element.prototype.scrollTo ??= () => {};

/** The calls made to `method path` (the path without its query unless it is given). */
export const callsTo = (method: string, path: string) =>
  calls.filter((c) => c.method === method && (c.path === path || c.path.split("?")[0] === path));
