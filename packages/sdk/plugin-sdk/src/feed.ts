import { api } from "@ever-one/api-client";
import { onLagged, subscribe } from "@ever-one/realtime";
import { type Accessor, createEffect, createSignal, on, onCleanup } from "solid-js";

/** One page of a cursor-paged list, as the API returns it. */
export interface Page<T> {
  items: T[];
  nextCursor: string | null;
}

export interface Feed<T> {
  items: Accessor<T[]>;
  /** The first page's error, while nothing has loaded. */
  error: Accessor<unknown>;
  ready: Accessor<boolean>;
  hasMore: () => boolean;
  loadingMore: Accessor<boolean>;
  /** Appends the next page. Rejects when it could not be loaded; the rows shown stay. */
  loadMore: () => Promise<void>;
  refresh: () => Promise<void>;
  retry: () => void;
  /** Puts rows on top (a live tail), skipping ones already shown. */
  prepend: (rows: T[]) => void;
}

/**
 * A cursor-paged list: the first page, "Load more", and refreshes on live topics that keep the
 * pages already loaded (new rows go on top, known rows update in place).
 *
 * A feed is one list: `url` is called for every request, but a change in what it reads does not
 * start over. To show a different list (other filters, another project), mount a new feed, e.g.
 * under a keyed `<Show>`. `LoadMore` from `@ever-one/ui` renders the button.
 */
export function createFeed<T>(options: {
  url: (cursor: string | null) => string;
  key: (item: T) => string;
  topics?: () => string[];
}): Feed<T> {
  const [items, setItems] = createSignal<T[]>([]);
  const [cursor, setCursor] = createSignal<string | null>(null);
  const [error, setError] = createSignal<unknown>(undefined);
  const [ready, setReady] = createSignal(false);
  const [loadingMore, setLoadingMore] = createSignal(false);
  let generation = 0;

  const merge = (head: T[], tail: T[]) => {
    const seen = new Set(head.map(options.key));
    return [...head, ...tail.filter((item) => !seen.has(options.key(item)))];
  };

  const refresh = async () => {
    const mine = ++generation;
    try {
      const page = await api.get<Page<T>>(options.url(null));
      if (mine !== generation) return;
      if (!ready()) setCursor(page.nextCursor);
      setItems((current) => merge(page.items, current));
      setError(undefined);
      setReady(true);
    } catch (e) {
      if (mine === generation && !ready()) setError(e);
    }
  };

  const loadMore = async () => {
    const after = cursor();
    if (!after || loadingMore()) return;
    setLoadingMore(true);
    try {
      const page = await api.get<Page<T>>(options.url(after));
      setItems((current) => merge(current, page.items));
      setCursor(page.nextCursor);
    } finally {
      setLoadingMore(false);
    }
  };

  if (options.topics) {
    const topics = options.topics;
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
  }

  void refresh();

  return {
    items,
    error,
    ready,
    hasMore: () => cursor() !== null,
    loadingMore,
    loadMore,
    refresh,
    retry: () => {
      setError(undefined);
      void refresh();
    },
    prepend: (rows) => setItems((current) => merge(rows, current)),
  };
}
