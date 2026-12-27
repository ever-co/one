import type { CommandItem, CommandSearch } from "@ever-one/plugin-sdk";
import { createRoot, createSignal } from "solid-js";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  createServerSearch,
  SEARCH_DEBOUNCE_MS,
  SEARCH_LIMIT,
  SEARCH_MIN_CHARS,
} from "./palette-search";

const item = (n: number): CommandItem => ({ label: `Result ${n}`, href: `/r/${n}` });

/** A provider that answers `count` results and records its calls. */
function provider(count: number, fail = false) {
  const calls: { query: string; signal: AbortSignal }[] = [];
  const search: CommandSearch = {
    group: "Search",
    search: (query, signal) => {
      calls.push({ query, signal });
      return fail
        ? Promise.reject(new TypeError("offline"))
        : Promise.resolve(Array.from({ length: count }, (_, i) => item(i)));
    },
    more: (query) => ({ label: `All results for “${query}”`, href: `/search?q=${query}` }),
  };
  return { search, calls };
}

let dispose: () => void = () => undefined;

function mount(providers: CommandSearch[]) {
  return createRoot((d) => {
    dispose = d;
    const [query, setQuery] = createSignal("");
    const search = createServerSearch(query, () => providers);
    return { ...search, setQuery };
  });
}

beforeEach(() => {
  vi.useFakeTimers();
});

afterEach(() => {
  dispose();
  vi.useRealTimers();
});

describe("palette server search", () => {
  it("hands each provider the scope the palette was opened in", async () => {
    const seen: unknown[] = [];
    const provider: CommandSearch = {
      group: "Resources",
      search: (_query, _signal, scope) => {
        seen.push(scope);
        return Promise.resolve([]);
      },
    };
    createRoot((d) => {
      dispose = d;
      const [query, setQuery] = createSignal("");
      const [project, setProject] = createSignal<string | null>("shop");
      createServerSearch(
        query,
        () => [provider],
        () => ({ projectId: project() }),
      );
      setQuery("web");
      queueMicrotask(() => setProject(null));
    });
    await vi.advanceTimersByTimeAsync(SEARCH_DEBOUNCE_MS);
    expect(seen).toEqual([{ projectId: null }]);
    dispose();
    seen.length = 0;
    createRoot((d) => {
      dispose = d;
      const [query, setQuery] = createSignal("");
      createServerSearch(
        query,
        () => [provider],
        () => ({ projectId: "shop" }),
      );
      setQuery("web");
    });
    await vi.advanceTimersByTimeAsync(SEARCH_DEBOUNCE_MS);
    expect(seen).toEqual([{ projectId: "shop" }]);
  });

  it("waits for a pause and a couple of characters", async () => {
    const p = provider(3);
    const s = mount([p.search]);
    s.setQuery("a".repeat(SEARCH_MIN_CHARS - 1));
    await vi.advanceTimersByTimeAsync(SEARCH_DEBOUNCE_MS * 2);
    expect(p.calls).toHaveLength(0);
    s.setQuery("ac");
    s.setQuery("acm");
    expect(s.pending()).toBe(true);
    await vi.advanceTimersByTimeAsync(SEARCH_DEBOUNCE_MS - 1);
    expect(p.calls).toHaveLength(0);
    await vi.advanceTimersByTimeAsync(1);
    expect(p.calls.map((c) => c.query)).toEqual(["acm"]);
    expect(s.pending()).toBe(false);
    const [group] = s.results();
    expect(group?.group).toBe("Search");
    expect(group?.items.map((i) => i.label)).toEqual([
      "Result 0",
      "Result 1",
      "Result 2",
      "All results for “acm”",
    ]);
  });

  it("shows at most eight results, then the link to all of them", async () => {
    const p = provider(20);
    const s = mount([p.search]);
    s.setQuery("  web  ");
    await vi.advanceTimersByTimeAsync(SEARCH_DEBOUNCE_MS);
    expect(p.calls[0]?.query).toBe("web");
    const items = s.results()[0]?.items ?? [];
    expect(items).toHaveLength(SEARCH_LIMIT + 1);
    expect(items.at(-1)?.href).toBe("/search?q=web");
  });

  it("aborts a call a newer query supersedes", async () => {
    let release: (items: CommandItem[]) => void = () => undefined;
    const signals: AbortSignal[] = [];
    const slow: CommandSearch = {
      group: "Search",
      search: (_query, signal) => {
        signals.push(signal);
        return new Promise((resolve) => {
          release = resolve;
        });
      },
    };
    const s = mount([slow]);
    s.setQuery("first");
    await vi.advanceTimersByTimeAsync(SEARCH_DEBOUNCE_MS);
    const late = release;
    s.setQuery("second");
    expect(signals[0]?.aborted).toBe(true);
    late([item(1)]);
    await vi.advanceTimersByTimeAsync(0);
    expect(s.results()).toEqual([]);
  });

  it("shows nothing (and keeps working) when the server cannot answer", async () => {
    const s = mount([provider(0, true).search]);
    s.setQuery("offline");
    await vi.advanceTimersByTimeAsync(SEARCH_DEBOUNCE_MS);
    expect(s.results()).toEqual([]);
    expect(s.pending()).toBe(false);
  });

  it("does nothing without a provider", async () => {
    const s = mount([]);
    s.setQuery("anything");
    await vi.advanceTimersByTimeAsync(SEARCH_DEBOUNCE_MS);
    expect(s.pending()).toBe(false);
    expect(s.results()).toEqual([]);
  });
});
