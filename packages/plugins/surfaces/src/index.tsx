import { definePlugin, onZeroProject } from "@ever-one/plugin-sdk";
import LayoutDashboard from "lucide-solid/icons/layout-dashboard";
import { lazy } from "solid-js";

/**
 * The framework's own dashboard views, fetched server-side from the project's running runtime,
 * validated fail-closed and rendered here. `?route=` picks the app's page, `?env=` the environment
 * whose runtime answers.
 */
export default definePlugin({
  id: "surfaces",
  name: "Dashboard",
  routes: [
    {
      path: "/projects/:projectId/surfaces",
      component: lazy(() => import("./pages/project-surfaces")),
    },
  ],
  nav: [
    {
      label: "Dashboard",
      href: "/projects/:projectId/surfaces",
      icon: LayoutDashboard,
      group: "project",
      section: "zero",
      when: onZeroProject,
      order: 15,
      permission: "surfaces:read",
    },
  ],
});
