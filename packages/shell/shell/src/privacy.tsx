import { createEffect, on, onCleanup, Show } from "solid-js";
import { Dynamic } from "solid-js/web";
import { createChunk } from "./chunk";
import { consented, consentShown } from "./consent";

/**
 * The privacy region: the consent banner while it is due (its own chunk), and page views only
 * while analytics is consented (the sender is its own chunk too, never loaded otherwise).
 */
export function Privacy(props: { patterns: readonly string[]; pathname: string }) {
  const Banner = createChunk(consentShown, () =>
    import("./consent-banner").then((m) => m.ConsentBanner),
  );
  const analytics = createChunk(
    () => consented("analytics"),
    () => import("./analytics"),
  );

  createEffect(
    on(
      () => (consented("analytics") ? analytics() : undefined),
      (module) => {
        if (!module) return;
        const tracker = module.startPageViews(props.patterns);
        // Each path the person visits, reported as its route pattern.
        createEffect(
          on(
            () => props.pathname,
            (path) => tracker.view(path),
          ),
        );
        onCleanup(() => tracker.stop());
      },
    ),
  );

  return (
    <Show when={consentShown() && Banner()}>
      {(component) => <Dynamic component={component()} />}
    </Show>
  );
}
