import { definePlugin, onZeroProject } from "@ever-one/plugin-sdk";
import Puzzle from "lucide-solid/icons/puzzle";
import { lazy } from "solid-js";

/**
 * A project's framework plugins, through the framework's own plugin admin: every list and change
 * is `0 plugin … --json` run as a task on a runner, so results arrive later, over the live topic.
 */
export default definePlugin({
  id: "integrations",
  name: "Integrations",
  routes: [
    {
      path: "/projects/:projectId/integrations",
      component: lazy(() => import("./pages/project-integrations")),
    },
  ],
  nav: [
    {
      label: "Integrations",
      href: "/projects/:projectId/integrations",
      icon: Puzzle,
      group: "project",
      section: "zero",
      when: onZeroProject,
      order: 80,
      permission: "integrations:read",
    },
  ],
});
