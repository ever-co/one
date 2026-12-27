import type { CommandItem, CommandSearch, NavScope } from "@ever-one/plugin-sdk";
import { type Accessor, createEffect, createSignal, on, onCleanup } from "solid-js";

/** The palette waits this long after the last keystroke before asking the server. */
export const SEARCH_DEBOUNCE_MS = 200;
/** Shorter queries stay local (navigation and commands only). */
export const SEARCH_MIN_CHARS = 2;
/** Server results shown, across providers. */
export const SEARCH_LIMIT = 8;

export interface ServerResults {
  /** The provider's group heading ("Search"). */
  group: string;
  items: CommandItem[];
}

/**
 * Server-backed palette results for `query`: debounced, from {@link SEARCH_MIN_CHARS} characters,
 * at most {@link SEARCH_LIMIT} results, each superseded call aborted. A provider that fails (the
 * server lacks it, or is unreachable) contributes nothing, so the palette works without it. The
 * previous results stay up while the next query is on its way.
 */
export function createServerSearch(
  query: Accessor<string>,
  providers: Accessor<CommandSearch[]>,
  /** Where the palette was opened (the project in the URL), handed to each provider. */
  scope: Accessor<NavScope> = () => ({ projectId: null }),
): { results: Accessor<ServerResults[]>; pending: Accessor<boolean> } {
  const [results, setResults] = createSignal<ServerResults[]>([]);
  const [pending, setPending] = createSignal(false);
  let timer: ReturnType<typeof setTimeout> | undefined;
  let controller: AbortController | undefined;

  const cancel = () => {
    clearTimeout(timer);
    controller?.abort();
    controller = undefined;
  };

  createEffect(
    on([() => query().trim(), providers, scope], ([q, list, where]) => {
      cancel();
      if (q.length < SEARCH_MIN_CHARS || list.length === 0) {
        setResults([]);
        setPending(false);
        return;
      }
      setPending(true);
      timer = setTimeout(async () => {
        const mine = new AbortController();
        controller = mine;
        const settled = await Promise.allSettled(list.map((p) => p.search(q, mine.signal, where)));
        if (mine.signal.aborted) return;
        let room = SEARCH_LIMIT;
        const next: ServerResults[] = [];
        for (const [i, outcome] of settled.entries()) {
          const provider = list[i];
          if (!provider || outcome.status !== "fulfilled" || room <= 0) continue;
          const items = outcome.value.slice(0, room);
          room -= items.length;
          if (items.length === 0) continue;
          const more = provider.more?.(q);
          next.push({ group: provider.group, items: more ? [...items, more] : items });
        }
        setResults(next);
        setPending(false);
      }, SEARCH_DEBOUNCE_MS);
    }),
  );
  onCleanup(cancel);
  return { results, pending };
}
