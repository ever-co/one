/**
 * Page views, sent only after analytics consent (the shell loads this chunk then, and stops it
 * when consent is withdrawn). An event names the **route pattern** (`/projects/:projectId`), never
 * the path itself: no query strings, no ids, no names. Events are batched (at most 20 a request,
 * the server's limit), sent after a pause, and flushed when the page is hidden.
 *
 * Transport: `POST /v1/analytics/events` through the API client, so it carries the session cookie
 * and the `x-one-csrf` header, with `keepalive` so a flush on `pagehide` outlives the page — what
 * `navigator.sendBeacon` is for, except a beacon cannot carry the CSRF header the server requires.
 */
import { ApiProblem, api } from "@ever-one/plugin-sdk";

export const ANALYTICS_PATH = "/v1/analytics/events";
/** The server accepts at most this many events per request. */
export const MAX_BATCH = 20;
/** Sent this long after the last page view (or at once when a batch is full). */
export const FLUSH_DEBOUNCE_MS = 3000;
/** What a path no route matches is reported as. */
export const UNMATCHED = "(unmatched)";

export interface ClientEvent {
  id: string;
  name: string;
  properties: Record<string, string>;
}

// ── route patterns ──────────────────────────────────────────────────────────

const segmentsOf = (path: string) => path.split(/[?#]/, 1)[0]?.split("/").filter(Boolean) ?? [];

/** How well `pattern` matches `segments`: its literal segments, or `-1` for no match. */
function score(pattern: string, segments: string[]): number {
  const parts = segmentsOf(pattern);
  let literal = 0;
  for (const [i, part] of parts.entries()) {
    if (part.startsWith("*")) return literal;
    const segment = segments[i];
    if (segment === undefined) return part.startsWith(":") && part.endsWith("?") ? literal : -1;
    if (part.startsWith(":")) continue;
    if (part !== segment) return -1;
    literal++;
  }
  return parts.length === segments.length ? literal : -1;
}

/**
 * The route pattern a path belongs to: the matching pattern with the most literal segments
 * (`/projects/new` beats `/projects/:projectId`), or {@link UNMATCHED}. Only patterns leave the
 * browser, so an id or a name in the path never does.
 */
export function routePattern(path: string, patterns: readonly string[]): string {
  const segments = segmentsOf(path);
  let best = UNMATCHED;
  let bestScore = -1;
  for (const pattern of patterns) {
    if (pattern.startsWith("*")) continue;
    const s = score(pattern, segments);
    if (s > bestScore) {
      best = pattern;
      bestScore = s;
    }
  }
  return best;
}

// ── ids ─────────────────────────────────────────────────────────────────────

const CROCKFORD = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/** A ULID-style id (26 characters: 48-bit time, then 80 random bits) for the server's dedupe. */
export function eventId(now = Date.now(), random?: Uint8Array): string {
  const bytes = random ?? crypto.getRandomValues(new Uint8Array(16));
  let time = "";
  let t = Math.max(0, Math.floor(now));
  for (let i = 0; i < 10; i++) {
    time = CROCKFORD.charAt(t % 32) + time;
    t = Math.floor(t / 32);
  }
  let rest = "";
  for (let i = 0; i < 16; i++) rest += CROCKFORD.charAt((bytes[i] ?? 0) % 32);
  return time + rest;
}

// ── the queue ───────────────────────────────────────────────────────────────

export interface Tracker {
  /** Records a page view of `path` (its route pattern is what is sent). */
  view: (path: string) => void;
  /** Sends what is queued now (page hidden). */
  flush: () => void;
  /** Stops for good and drops what is queued (consent withdrawn). */
  stop: () => void;
}

/**
 * A page-view queue over `send`: batches of at most {@link MAX_BATCH}, sent
 * {@link FLUSH_DEBOUNCE_MS} after the last view. `send` resolving `false` ends tracking for the
 * session (the server does not take analytics).
 */
export function createTracker(options: {
  patterns: readonly string[];
  send: (events: ClientEvent[]) => Promise<boolean>;
  debounceMs?: number;
  now?: () => number;
}): Tracker {
  let queue: ClientEvent[] = [];
  let timer: ReturnType<typeof setTimeout> | undefined;
  let stopped = false;

  const stop = () => {
    stopped = true;
    queue = [];
    clearTimeout(timer);
  };
  const flush = () => {
    clearTimeout(timer);
    timer = undefined;
    while (!stopped && queue.length > 0) {
      const batch = queue.slice(0, MAX_BATCH);
      queue = queue.slice(MAX_BATCH);
      void options.send(batch).then(
        (ok) => {
          if (!ok) stop();
        },
        () => undefined,
      );
    }
  };
  const view = (path: string) => {
    if (stopped) return;
    queue.push({
      id: eventId(options.now?.() ?? Date.now()),
      name: "page.viewed",
      properties: { path: routePattern(path, options.patterns) },
    });
    if (queue.length >= MAX_BATCH) {
      flush();
      return;
    }
    clearTimeout(timer);
    timer = setTimeout(flush, options.debounceMs ?? FLUSH_DEBOUNCE_MS);
  };
  return { view, flush, stop };
}

/** Sends a batch; `false` when the server does not take analytics (so stop asking). */
async function send(events: ClientEvent[]): Promise<boolean> {
  try {
    await api.post(ANALYTICS_PATH, events, { keepalive: true });
    return true;
  } catch (error) {
    // 404: no analytics on this server. Anything else (offline, a refusal): drop this batch only.
    return !(error instanceof ApiProblem && error.status === 404);
  }
}

/** Starts page views for the app's route `patterns`; `stop()` when consent is withdrawn. */
export function startPageViews(patterns: readonly string[]): Tracker {
  const tracker = createTracker({ patterns, send });
  const onHide = () => {
    if (document.visibilityState === "hidden") tracker.flush();
  };
  const onPageHide = () => tracker.flush();
  document.addEventListener("visibilitychange", onHide);
  window.addEventListener("pagehide", onPageHide);
  return {
    view: tracker.view,
    flush: tracker.flush,
    stop: () => {
      tracker.stop();
      document.removeEventListener("visibilitychange", onHide);
      window.removeEventListener("pagehide", onPageHide);
    },
  };
}
