import { createRoot, createSignal } from "solid-js";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { useLiveQuery } from "./live-query";

// The live stream, by hand: tests deliver topic events and lag signals themselves.
const live = vi.hoisted(() => ({
  topics: new Map<string, Set<() => void>>(),
  lagged: new Set<() => void>(),
}));
vi.mock("@ever-one/realtime", () => ({
  subscribe: (topic: string, handler: () => void) => {
    const set = live.topics.get(topic) ?? new Set();
    set.add(handler);
    live.topics.set(topic, set);
    return () => set.delete(handler);
  },
  onLagged: (handler: () => void) => {
    live.lagged.add(handler);
    return () => live.lagged.delete(handler);
  },
}));

function emit(topic: string) {
  for (const handler of live.topics.get(topic) ?? []) handler();
}

function subscribed(topic: string): number {
  return live.topics.get(topic)?.size ?? 0;
}

/** A response the test resolves when it wants to. */
function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((r) => {
    resolve = r;
  });
  return { promise, resolve };
}

/** Lets pending promises and resource updates settle. */
async function flush() {
  await vi.advanceTimersByTimeAsync(0);
}

/** Mounts a live query in its own root; `dispose` unmounts it. */
function mount<T>(fetcher: () => Promise<T>, topics: () => string[]) {
  return createRoot((dispose) => {
    const [data, controls] = useLiveQuery(fetcher, topics);
    return { data, controls, dispose };
  });
}

beforeEach(() => {
  vi.useFakeTimers();
  live.topics.clear();
  live.lagged.clear();
});

afterEach(() => {
  vi.useRealTimers();
});

describe("useLiveQuery", () => {
  it("fetches a new query when a signal the fetcher reads changes", async () => {
    const [project, setProject] = createSignal("acme");
    const fetcher = vi.fn(() => Promise.resolve(`deployments of ${project()}`));
    const q = mount(fetcher, () => []);
    await flush();
    expect(q.data()).toBe("deployments of acme");
    expect(fetcher).toHaveBeenCalledTimes(1);

    setProject("globex");
    expect(fetcher).toHaveBeenCalledTimes(2);
    // A different query: nothing of the old project's data is shown while it loads.
    expect(q.data()).toBeUndefined();
    expect(q.data.loading).toBe(true);
    await flush();
    expect(q.data()).toBe("deployments of globex");
    expect(q.data.state).toBe("ready");
    q.dispose();
  });

  it("drops the old query's error when the inputs change", async () => {
    const [id, setId] = createSignal("missing");
    const fetcher = vi.fn(() =>
      id() === "missing" ? Promise.reject(new Error("not found")) : Promise.resolve(id()),
    );
    const q = mount(fetcher, () => []);
    await flush();
    expect(q.data.error).toBeInstanceOf(Error);

    setId("present");
    expect(q.data.error).toBeUndefined();
    await flush();
    expect(q.data()).toBe("present");
    q.dispose();
  });

  it("ignores the answer to a superseded query", async () => {
    const [id, setId] = createSignal(0);
    const answers = [deferred<string>(), deferred<string>()];
    const q = mount(
      () => (answers[id()] as { promise: Promise<string> }).promise,
      () => [],
    );
    setId(1);
    answers[1]?.resolve("second");
    await flush();
    answers[0]?.resolve("first");
    await flush();
    expect(q.data()).toBe("second");
    q.dispose();
  });

  it("re-fetches the same query in place on topic events, coalesced", async () => {
    const answers = [deferred<number>(), deferred<number>()];
    let call = 0;
    const fetcher = vi.fn(() => (answers[call++] as { promise: Promise<number> }).promise);
    const q = mount(fetcher, () => ["deployments:w1"]);
    answers[0]?.resolve(1);
    await flush();
    expect(q.data()).toBe(1);

    emit("deployments:w1");
    emit("deployments:w1");
    emit("deployments:w1");
    await vi.advanceTimersByTimeAsync(100);
    expect(fetcher).toHaveBeenCalledTimes(1);
    await vi.advanceTimersByTimeAsync(50);
    expect(fetcher).toHaveBeenCalledTimes(2);
    // A refresh, not a new query: the current data stays until the new snapshot lands.
    expect(q.data()).toBe(1);
    expect(q.data.loading).toBe(true);
    answers[1]?.resolve(2);
    await flush();
    expect(q.data()).toBe(2);
    q.dispose();
  });

  it("still follows topic events after the inputs changed", async () => {
    const [env, setEnv] = createSignal("production");
    const fetcher = vi.fn(() => Promise.resolve(env()));
    const q = mount(fetcher, () => ["deployments:w1"]);
    await flush();
    setEnv("preview");
    await flush();
    expect(fetcher).toHaveBeenCalledTimes(2);

    emit("deployments:w1");
    await vi.advanceTimersByTimeAsync(150);
    expect(fetcher).toHaveBeenCalledTimes(3);
    expect(q.data()).toBe("preview");
    q.dispose();
  });

  it("moves its subscriptions and re-fetches when the topics change", async () => {
    const [workspace, setWorkspace] = createSignal("w1");
    const fetcher = vi.fn(() => Promise.resolve("snapshot"));
    const q = mount(fetcher, () => [`projects:${workspace()}`]);
    await flush();
    expect(subscribed("projects:w1")).toBe(1);

    setWorkspace("w2");
    expect(subscribed("projects:w1")).toBe(0);
    expect(subscribed("projects:w2")).toBe(1);
    await vi.advanceTimersByTimeAsync(150);
    expect(fetcher).toHaveBeenCalledTimes(2);
    q.dispose();
    expect(subscribed("projects:w2")).toBe(0);
  });

  it("fetches once when one signal changes both the inputs and the topics", async () => {
    const [workspace, setWorkspace] = createSignal("w1");
    const fetcher = vi.fn(() => Promise.resolve(`conversations in ${workspace()}`));
    const q = mount(fetcher, () => [`assistant:${workspace()}`]);
    await flush();

    setWorkspace("w2");
    await vi.advanceTimersByTimeAsync(150);
    expect(fetcher).toHaveBeenCalledTimes(2);
    expect(q.data()).toBe("conversations in w2");
    q.dispose();
  });

  it("re-fetches after a lag signal, and refetch/mutate act on the current query", async () => {
    const [id, setId] = createSignal(1);
    const fetcher = vi.fn(() => Promise.resolve(id() * 10));
    const q = mount(fetcher, () => []);
    await flush();
    setId(2);
    await flush();

    for (const handler of live.lagged) handler();
    await vi.advanceTimersByTimeAsync(150);
    expect(fetcher).toHaveBeenCalledTimes(3);

    q.controls.mutate(99);
    expect(q.data()).toBe(99);
    q.controls.refetch();
    await flush();
    expect(fetcher).toHaveBeenCalledTimes(4);
    expect(q.data()).toBe(20);
    q.dispose();
  });
});
