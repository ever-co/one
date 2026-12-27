import { Button, EmptyState, Loading } from "@ever-one/ui";
import TriangleAlert from "lucide-solid/icons/triangle-exclamation-point";
import { type Component, createSignal, Match, Switch } from "solid-js";

/** A route component declared with Solid's `lazy()`: its code is a separate chunk. */
type Preloadable = Component & { preload?: () => Promise<unknown> };

/**
 * Renders a route whose page is code-split. Plugins declare pages with
 * `lazy(() => import("./pages/…"))`; this shows the shared loading state until the chunk has
 * arrived (the router starts the download when the route matches, and on link hover), and a
 * reload prompt if it cannot be fetched (typically a new deploy replaced it). Eager components are
 * returned as they are.
 *
 * Deliberately not a `<Suspense>` boundary: pages read their resources directly, and a boundary
 * above them would swap the whole page for the fallback on every live re-fetch.
 */
export function withPageFallback(page: Preloadable): Preloadable {
  const preload = page.preload;
  if (!preload) return page;
  let loaded = false;
  const Page: Component = (props) => {
    const [state, setState] = createSignal<"loading" | "ready" | "failed">(
      loaded ? "ready" : "loading",
    );
    if (!loaded) {
      preload().then(
        () => {
          loaded = true;
          setState("ready");
        },
        () => setState("failed"),
      );
    }
    // Once the chunk is in, `lazy()` renders the page synchronously, with no resource of its own.
    const Ready = page;
    return (
      <Switch fallback={<Loading />}>
        <Match when={state() === "ready"}>
          <Ready {...props} />
        </Match>
        <Match when={state() === "failed"}>
          <EmptyState
            icon={<TriangleAlert class="h-5 w-5" />}
            title="This page didn't load"
            description="Ever One may have been updated since you opened it. Reload to get the latest version."
            action={<Button onClick={() => window.location.reload()}>Reload</Button>}
          />
        </Match>
      </Switch>
    );
  };
  return Object.assign(Page, { preload });
}
