import { type Crumb, pageCrumbs, setPageCrumbs } from "@ever-one/plugin-host";
import { createEffect, onCleanup } from "solid-js";

/**
 * Adds crumbs to the header's breadcrumb after the page's navigation item: what is open on the
 * page (a resource's name), reactive. They go when the page goes.
 *
 *     useBreadcrumb(() => [{ label: resource().name }]);
 */
export function useBreadcrumb(crumbs: () => Crumb[]): void {
  let mine: Crumb[] | undefined;
  createEffect(() => {
    mine = crumbs();
    setPageCrumbs(mine);
  });
  onCleanup(() => {
    // The next page may have set its own already: clear only what this page set.
    if (pageCrumbs() === mine) setPageCrumbs([]);
  });
}
