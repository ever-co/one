import { definePlugin } from "@ever-one/plugin-sdk";
import Workflow from "lucide-solid/icons/workflow";
import { lazy } from "solid-js";
import { ActivityCenter } from "./activity";

/**
 * Operations: the console face of the program engine (spec 023). The engine and its routes are
 * core (`/v1/programs`); this plugin is only the page. Kind pages embed the same timeline
 * (`ProgramTimeline` from `@ever-one/programs`) for their subject.
 */
export default definePlugin({
  id: "programs",
  name: "Operations",
  routes: [
    { path: "/operations", component: lazy(() => import("./pages/operations")) },
    { path: "/operations/:programId", component: lazy(() => import("./pages/operation")) },
  ],
  // The activity centre: running and waiting operations, the last finished, and a toast when
  // work the person started ends.
  headerActions: [ActivityCenter],
  // A pasted operation id opens it.
  commandSearch: {
    group: "Operations",
    search: async (query) => {
      const id = query.trim();
      return /^prg_[0-9A-Za-z]{8,}$/.test(id)
        ? [
            {
              label: `Open ${id}`,
              hint: "Operation id",
              href: `/operations/${encodeURIComponent(id)}`,
            },
          ]
        : [];
    },
  },
  overviewCards: [
    {
      id: "operations",
      order: 30,
      permission: "programs:read",
      component: lazy(() => import("./overview-card")),
    },
  ],
  nav: [
    {
      label: "Operations",
      href: "/operations",
      icon: Workflow,
      group: "workspace",
      section: "activity",
      order: 10,
      pin: 30,
    },
  ],
});
