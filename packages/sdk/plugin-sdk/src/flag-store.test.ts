import { createSignal } from "solid-js";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createFlagStore, FLAGS_REFRESH_MS } from "./flag-store";
import { useFlag } from "./flags";

// The API and the session, by hand: each test sets what `/v1/flags` answers and who is signed in.
const fake = vi.hoisted(() => ({
  get: (_path: string): Promise<unknown> => Promise.resolve({}),
  calls: [] as string[],
  me: (): unknown => undefined,
}));

vi.mock("@ever-one/api-client", () => ({
  api: {
    get: (path: string) => {
      fake.calls.push(path);
      return fake.get(path);
    },
  },
}));
vi.mock("@ever-one/session", () => ({ me: () => fake.me() }));

const person = (workspace = "ws_1") => ({ account: { id: "acc_1" }, workspace: { id: workspace } });

let setMe: (value: unknown) => void = () => undefined;
let store: ReturnType<typeof createFlagStore> | undefined;

/** A store for this test; `on(key)` reads one flag. */
function mount() {
  store = createFlagStore();
  const flags = store.flags;
  return (key: string) => flags()[key] === true;
}

async function flush() {
  await vi.advanceTimersByTimeAsync(5);
}

beforeEach(() => {
  vi.useFakeTimers();
  fake.calls = [];
  fake.get = () => Promise.resolve({});
  const [me, set] = createSignal<unknown>(undefined);
  fake.me = me;
  setMe = (value) => set(() => value);
});

afterEach(() => {
  store?.dispose();
  store = undefined;
  vi.useRealTimers();
});

describe("flags", () => {
  it("are off until the session's flags arrive, then follow them", async () => {
    fake.get = () => Promise.resolve({ beta: true, other: false, weird: "yes" });
    const on = mount();
    expect(on("beta")).toBe(false);
    await flush();
    expect(fake.calls).toEqual([]); // nobody signed in yet
    setMe(person());
    await flush();
    expect(fake.calls).toEqual(["/v1/flags"]);
    expect(on("beta")).toBe(true);
    expect(on("other")).toBe(false);
    expect(on("weird")).toBe(false);
    expect(on("missing")).toBe(false);
  });

  it("are fetched once per session and again on focus, at most every 30 s", async () => {
    fake.get = () => Promise.resolve({ beta: false });
    const on = mount();
    setMe(person());
    await flush();
    expect(fake.calls).toHaveLength(1);
    window.dispatchEvent(new Event("focus"));
    await flush();
    expect(fake.calls).toHaveLength(1);
    fake.get = () => Promise.resolve({ beta: true });
    await vi.advanceTimersByTimeAsync(FLAGS_REFRESH_MS);
    window.dispatchEvent(new Event("focus"));
    await flush();
    expect(fake.calls).toHaveLength(2);
    expect(on("beta")).toBe(true);
  });

  it("are fetched again for another workspace and cleared on sign-out", async () => {
    fake.get = () => Promise.resolve({ beta: true });
    const on = mount();
    setMe(person("ws_1"));
    await flush();
    setMe(person("ws_2"));
    await flush();
    expect(fake.calls).toHaveLength(2);
    expect(on("beta")).toBe(true);
    setMe(null);
    await flush();
    expect(on("beta")).toBe(false);
  });

  it("read as off when the server has no flags", async () => {
    fake.get = () => Promise.reject(new TypeError("offline"));
    const on = mount();
    setMe(person());
    await flush();
    expect(on("beta")).toBe(false);
  });

  it("are read with useFlag, which loads the store on first use", async () => {
    vi.useRealTimers();
    fake.get = () => Promise.resolve({ beta: true });
    setMe(person());
    const beta = useFlag("beta");
    expect(beta()).toBe(false);
    await vi.waitFor(() => expect(beta()).toBe(true));
    expect(useFlag("other")()).toBe(false);
  });
});
