import { api, me, useLiveQuery } from "@ever-one/plugin-sdk";
import { type Accessor, createMemo, createSignal } from "solid-js";
import { joinPages } from "./model";

/** The workspace's job events: what is on screen is read again when a run starts or ends. */
export const jobsTopics = () => (me() ? [`jobs:${me()?.workspace.id}`] : []);

/**
 * A live list of the jobs API, a page at a time. The first page follows the workspace's job
 * events; "Load more" asks for the page after (`?before=`), and a change in what `url` reads
 * (another filter, another job) starts the list over. `feed` is what `LoadMore` takes.
 */
export function usePages<T extends { id: string }, P extends { next: string | null }>(
  url: (before: string | null) => string,
  rowsOf: (page: P) => T[],
) {
  const [first, { refetch }] = useLiveQuery(() => api.get<P>(url(null)), jobsTopics);
  const [older, setOlder] = createSignal<{ list: string; rows: T[]; next: string | null }>();
  const [loadingMore, setLoadingMore] = createSignal(false);

  const list = createMemo<{ list: string; rows: T[]; next: string | null }>(
    (held) => {
      const address = url(null);
      const page = first.error ? undefined : first();
      if (!page) return { list: address, rows: [], next: null };
      // The rows held until now close the gap between a first page that moved on and the older ones.
      const mine = held.list === address ? held.rows : [];
      const more = older()?.list === address ? older() : undefined;
      return {
        list: address,
        rows: joinPages({ rows: rowsOf(page), next: page.next }, [...mine, ...(more?.rows ?? [])]),
        next: page.next && more ? more.next : page.next,
      };
    },
    { list: "", rows: [], next: null },
  );

  const loadMore = async () => {
    const { list: address, next: before } = list();
    if (!before || loadingMore()) return;
    setLoadingMore(true);
    try {
      const page = await api.get<P>(url(before));
      setOlder((held) => ({
        list: address,
        rows: [...(held?.list === address ? held.rows : []), ...rowsOf(page)],
        next: page.next,
      }));
    } finally {
      setLoadingMore(false);
    }
  };

  const rows: Accessor<T[]> = () => list().rows;
  return {
    /** The first page, for `Loaded`. */
    first,
    rows,
    refetch,
    feed: { hasMore: () => list().next !== null, loadingMore, loadMore },
    /** Puts what an action answered in the place of its row, on whichever page it is. */
    replace: (row: T) =>
      setOlder((held) =>
        held ? { ...held, rows: held.rows.map((r) => (r.id === row.id ? row : r)) } : held,
      ),
  };
}
