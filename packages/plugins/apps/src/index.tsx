import { definePlugin } from "@ever-one/plugin-sdk";
import AppWindow from "lucide-solid/icons/app-window";
import { lazy } from "solid-js";

/**
 * The apps catalogue (spec 021): the apps this installation runs or announces, from `GET /v1/apps`.
 * The first tile of the Marketplace section.
 */
export default definePlugin({
  id: "apps",
  name: "Apps",
  routes: [{ path: "/apps", component: lazy(() => import("./pages/catalogue")) }],
  nav: [
    {
      label: "Apps",
      href: "/apps",
      icon: AppWindow,
      group: "workspace",
      section: "marketplace",
      order: 10,
    },
  ],
});
