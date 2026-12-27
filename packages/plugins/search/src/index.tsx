import { api, definePlugin } from "@ever-one/plugin-sdk";
import { lazy } from "solid-js";
import type { SearchResponse } from "./model";

/**
 * Search: `/search?q=` across projects, members, domains, deployments and actions, and the same
 * results in the command palette (Ctrl K). No nav item: the header's search box is the entry.
 * The rules (`model`) load with the first palette search or the page, not with the app.
 */
export default definePlugin({
  id: "search",
  name: "Search",
  routes: [{ path: "/search", component: lazy(() => import("./pages/search")) }],
  commandSearch: {
    group: "Search",
    search: async (query, signal) => {
      const { PALETTE_LIMIT, paletteItems, searchPath } = await import("./model");
      const answer = await api.get<SearchResponse>(searchPath(query, PALETTE_LIMIT), { signal });
      return paletteItems(answer.results ?? []);
    },
    more: (query) => ({
      label: `All results for “${query}”`,
      hint: "Search",
      href: `/search?q=${encodeURIComponent(query)}`,
    }),
  },
});
