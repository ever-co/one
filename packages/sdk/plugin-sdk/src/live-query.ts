import { onLagged, subscribe } from "@ever-one/realtime";
import {
  createEffect,
  createMemo,
  createResource,
  on,
  onCleanup,
  type Resource,
  untrack,
} from "solid-js";

/**
 * A resource that follows both its inputs and its live topics. The page renders from the snapshot
 * first; the stream only says "this changed".
 *
 * - **Inputs.** The signals `fetcher` reads before its first `await` (route params, props, filters,
 *   `me()`) are tracked. When one changes it is a different query: the old data and any error are
 *   dropped, so the page shows its loading state exactly as a freshly mounted one would, and the
 *   new snapshot is fetched. A response to a superseded query is ignored.
 * - **Topics.** An event on any of `topics` (or a lag signal) re-fetches the same query in place:
 *   the current data stays on screen until the new snapshot replaces it. Events are coalesced: a
 *   burst of N events inside `debounceMs` causes one re-fetch. `topics` is reactive too: when it
 *   changes (the session finished loading, the team switched), the subscriptions move and the data
 *   is re-fetched.
 */
export function useLiveQuery<T>(
  fetcher: () => Promise<T>,
  topics: () => string[],
  debounceMs = 150,
): [Resource<T>, { refetch: () => void; mutate: (value: T) => void }] {
  // Set while a query created in this synchronous batch is loading anyway, so a topics change
  // caused by the same signal (`me()`) does not fetch it a second time.
  let fresh = false;
  // One resource per query. The memo runs the fetcher in a tracking scope, so what it reads is the
  // query's identity; the resource re-runs it (untracked) for topic refreshes.
  const query = createMemo(() => {
    let first: Promise<T> | undefined = run(fetcher);
    fresh = true;
    queueMicrotask(() => {
      fresh = false;
    });
    const [data, actions] = createResource<T>(() => {
      const pending = first ?? run(fetcher);
      first = undefined;
      return pending;
    });
    return { data, actions };
  });

  // A stable accessor over whichever query is current.
  const current = () => query().data;
  const data = Object.defineProperties(() => current()(), {
    state: { get: () => current().state },
    loading: { get: () => current().loading },
    error: { get: () => current().error },
    latest: { get: () => current().latest },
  }) as Resource<T>;

  const refetch = () => void untrack(query).actions.refetch();
  let timer: ReturnType<typeof setTimeout> | undefined;
  const schedule = () => {
    clearTimeout(timer);
    timer = setTimeout(refetch, debounceMs);
  };
  createEffect(
    on(
      () => topics().join(","),
      (joined, previous) => {
        const offs = joined ? joined.split(",").map((topic) => subscribe(topic, schedule)) : [];
        if (previous !== undefined && !fresh) schedule();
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
  return [data, { refetch, mutate: (value: T) => untrack(query).actions.mutate(() => value) }];
}

/** Calls the fetcher; a synchronous throw becomes a failed load rather than a broken page. */
function run<T>(fetcher: () => Promise<T>): Promise<T> {
  try {
    return fetcher();
  } catch (error) {
    return Promise.reject(error);
  }
}
