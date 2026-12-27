import { definePlugin } from "@ever-one/plugin-sdk";
import GitBranch from "lucide-solid/icons/git-branch";
import { lazy } from "solid-js";

/** The kinds that build from a source (spec 029: the kinds registered `with_source`). */
const KINDS_WITH_SOURCE = ["app", "job"];

/**
 * Git connections and a resource's source (spec 029 / H08): Team settings → Git connections to link
 * a host and browse it, and a Source tab on the resource page with the binding's health and the
 * picker that sets its repository and branch.
 */
export default definePlugin({
  id: "sources",
  name: "Sources",
  routes: [{ path: "/settings/git", component: lazy(() => import("./pages/connections")) }],
  nav: [
    {
      label: "Git connections",
      href: "/settings/git",
      icon: GitBranch,
      group: "team",
      order: 290,
      permission: "sources:read",
    },
  ],
  resourceTabs: [
    {
      id: "source",
      label: "Source",
      kinds: KINDS_WITH_SOURCE,
      order: 18,
      permission: "sources:read",
      component: lazy(() => import("./source-tab")),
    },
  ],
  commands: () => [{ label: "Git connections", hint: "Team", href: "/settings/git" }],
});
