import { type Accessor, createEffect, createSignal } from "solid-js";

/** Runs `run` once the browser is idle (soon at the latest): after the first paint, off its path. */
export function whenIdle(run: () => void): void {
  if (typeof requestIdleCallback === "function") requestIdleCallback(run, { timeout: 2000 });
  else setTimeout(run, 1);
}

/**
 * A separately chunked module (or component), loaded the first time `when()` holds, once the
 * browser is idle. `undefined` until then, so the caller renders nothing meanwhile. Unlike Solid's
 * `lazy()` this never suspends, so no `<Suspense>` above it swaps the page out while it loads; a
 * failed load is tried again the next time `when()` turns true.
 */
export function createChunk<T>(
  when: () => boolean,
  load: () => Promise<T>,
): Accessor<T | undefined> {
  const [value, setValue] = createSignal<T>();
  let started = false;
  createEffect(() => {
    if (started || !when()) return;
    started = true;
    whenIdle(() => {
      load().then(
        (loaded) => setValue(() => loaded),
        () => {
          started = false;
        },
      );
    });
  });
  return value;
}
