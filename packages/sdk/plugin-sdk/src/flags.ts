import { type Accessor, createSignal } from "solid-js";
import type { FlagMap } from "./flag-store";

// The store (request, focus refresh) is its own chunk, loaded once a flag is first read and the
// browser is idle: reading a flag never adds to the first paint or holds a page up.
const [store, setStore] = createSignal<Accessor<FlagMap>>();
let loading = false;

function start(): void {
  if (loading) return;
  loading = true;
  const load = () =>
    void import("./flag-store").then(
      (m) => setStore(() => m.createFlagStore().flags),
      () => {
        loading = false; // try again on the next read
      },
    );
  if (typeof requestIdleCallback === "function") requestIdleCallback(load, { timeout: 2000 });
  else setTimeout(load, 1);
}

/**
 * Whether feature flag `key` is on for the signed-in person, as a reactive accessor. The session's
 * flags come from `GET /v1/flags`, fetched once per session (again for another account or
 * workspace, and on window focus). Off while loading, when unknown, and when the server has no
 * flags: a flag only ever adds something.
 */
export function useFlag(key: string): Accessor<boolean> {
  start();
  return () => store()?.()[key] === true;
}
