/**
 * Live topics for the page. One `EventSource` per tab carries every topic any component asked for;
 * subscribing or unsubscribing re-opens it (debounced) with the new set. While disconnected the
 * {@link liveStatus} is `offline` and {@link asOf} says when data was last fresh — screens show
 * "as of {time}" rather than pretending (constitution IV). Mutations never go through here.
 */
import { createSignal, onCleanup } from "solid-js";

/** The event envelope (`id`, `seq`, `topic`, `type`, `ts`, `data`). */
export interface LiveEvent<T = unknown> {
  id: string;
  seq: number;
  topic: string;
  type: string;
  ts: string;
  data: T;
}

export type LiveStatus = "idle" | "connecting" | "live" | "offline";

type Handler = (event: LiveEvent) => void;

const handlers = new Map<string, Set<Handler>>();
const lagHandlers = new Set<() => void>();
const [status, setStatus] = createSignal<LiveStatus>("idle");
const [freshAt, setFreshAt] = createSignal<Date | null>(null);
let source: EventSource | null = null;
let reopenTimer: ReturnType<typeof setTimeout> | undefined;
let retry = 0;

/** Connection state, reactive. */
export const liveStatus = status;
/** When the stream last delivered (or connected), reactive. */
export const asOf = freshAt;

function topicsParam(): string {
  return [...handlers.keys()].sort().join(",");
}

function open(): void {
  source?.close();
  source = null;
  const topics = topicsParam();
  if (!topics || typeof EventSource === "undefined") {
    setStatus("idle");
    return;
  }
  setStatus("connecting");
  const es = new EventSource(`/rt/sse?topics=${encodeURIComponent(topics)}`);
  source = es;
  es.onopen = () => {
    retry = 0;
    setStatus("live");
    setFreshAt(new Date());
  };
  es.addEventListener("message", (raw) => {
    setFreshAt(new Date());
    let event: LiveEvent;
    try {
      event = JSON.parse((raw as MessageEvent<string>).data) as LiveEvent;
    } catch {
      return;
    }
    for (const handler of handlers.get(event.topic) ?? []) handler(event);
  });
  es.addEventListener("lagged", () => {
    for (const handler of lagHandlers) handler();
  });
  es.onerror = () => {
    setStatus("offline");
    if (es.readyState === EventSource.CLOSED) {
      es.close();
      if (source === es) source = null;
      const delay = Math.min(30_000, 1000 * 2 ** retry++);
      reopenTimer = setTimeout(open, delay);
    }
  };
}

function scheduleReopen(): void {
  clearTimeout(reopenTimer);
  reopenTimer = setTimeout(open, 50);
}

/** Subscribes a handler to a topic; returns the unsubscribe function. */
export function subscribe(topic: string, handler: Handler): () => void {
  let set = handlers.get(topic);
  const isNew = !set;
  if (!set) {
    set = new Set();
    handlers.set(topic, set);
  }
  set.add(handler);
  if (isNew) scheduleReopen();
  return () => {
    const current = handlers.get(topic);
    current?.delete(handler);
    if (current && current.size === 0) {
      handlers.delete(topic);
      scheduleReopen();
    }
  };
}

/** Called when the stream says this tab fell behind: re-fetch snapshots. */
export function onLagged(handler: () => void): () => void {
  lagHandlers.add(handler);
  return () => lagHandlers.delete(handler);
}

/** Solid helper: subscribe for the lifetime of the calling component. */
export function useTopic<T = unknown>(
  topic: string | undefined | null,
  handler: (event: LiveEvent<T>) => void,
): void {
  if (!topic) return;
  const off = subscribe(topic, handler as Handler);
  onCleanup(off);
}
