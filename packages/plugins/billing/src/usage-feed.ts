import { api, onLagged, subscribe } from "@ever-one/plugin-sdk";
import { createEffect, createSignal, on, onCleanup } from "solid-js";
import type { UsageEvent } from "./model";

/**
 * The usage log as a feed: `createFeed`'s behaviour (the first page, "Load more", live refreshes
 * that keep the pages already loaded and put new rows on top) over this endpoint's keyset paging
 * — a bare array, newest first, the next page asked with the last row's `before=<at>&before_id=<id>` — which
 * `createFeed`'s `{items, nextCursor}` pages do not fit. `LoadMore` from the UI kit renders it.
 */
export function createUsageFeed(topics: () => string[], limit = 50) {
  const [items, setItems] = createSignal<UsageEvent[]>([]);
  const [error, setError] = createSignal<unknown>(undefined);
  const [ready, setReady] = createSignal(false);
  const [more, setMore] = createSignal(false);
  const [loadingMore, setLoadingMore] = createSignal(false);
  let generation = 0;

  const url = (before?: UsageEvent) => {
    const q = new URLSearchParams({ limit: String(limit) });
    if (before) {
      // Keyset on (at, id): rows sharing the boundary instant are never skipped.
      q.set("before", before.at);
      q.set("before_id", before.id);
    }
    return `/v1/billing/usage?${q.toString()}`;
  };
  const merge = (head: UsageEvent[], tail: UsageEvent[]) => {
    const seen = new Set(head.map((e) => e.id));
    return [...head, ...tail.filter((e) => !seen.has(e.id))];
  };

  const refresh = async () => {
    const mine = ++generation;
    try {
      const page = await api.get<UsageEvent[]>(url());
      if (mine !== generation) return;
      if (!ready()) setMore(page.length >= limit);
      setItems((current) => merge(page, current));
      setError(undefined);
      setReady(true);
    } catch (e) {
      if (mine === generation && !ready()) setError(e);
    }
  };

  const loadMore = async () => {
    const last = items().at(-1);
    if (!last || loadingMore()) return;
    setLoadingMore(true);
    try {
      const page = await api.get<UsageEvent[]>(url(last));
      setItems((current) => merge(current, page));
      setMore(page.length >= limit);
    } finally {
      setLoadingMore(false);
    }
  };

  let timer: ReturnType<typeof setTimeout> | undefined;
  const schedule = () => {
    clearTimeout(timer);
    timer = setTimeout(() => void refresh(), 150);
  };
  createEffect(
    on(
      () => topics().join(","),
      (joined) => {
        const offs = joined ? joined.split(",").map((topic) => subscribe(topic, schedule)) : [];
        onCleanup(() => {
          for (const off of offs) off();
        });
      },
    ),
  );
  const offLagged = onLagged(schedule);
  onCleanup(() => {
    clearTimeout(timer);
    offLagged();
  });

  void refresh();

  return {
    items,
    error,
    ready,
    hasMore: () => more(),
    loadingMore,
    loadMore,
    refresh,
    retry: () => {
      setError(undefined);
      void refresh();
    },
  };
}
