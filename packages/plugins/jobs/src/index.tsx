import { definePlugin } from "@ever-one/plugin-sdk";
import Clock from "lucide-solid/icons/clock";
import { lazy } from "solid-js";

/**
 * Jobs (spec 040 decision 30): a Jobs tab on each resource that can have them (its jobs, their
 * next occurrences, their runs, and a command run once), the workspace's Jobs page (the failing,
 * suspended and missed ones apart), and a Tasks section on each server (its built-in tasks, and
 * its host tasks).
 */
export default definePlugin({
  id: "jobs",
  name: "Jobs",
  routes: [{ path: "/jobs", component: lazy(() => import("./pages/team-jobs")) }],
  nav: [
    {
      label: "Jobs",
      href: "/jobs",
      icon: Clock,
      group: "workspace",
      section: "activity",
      order: 38,
      permission: "jobs:read",
    },
  ],
  resourceTabs: [
    {
      id: "jobs",
      label: "Jobs",
      kinds: ["app", "stack", "job"],
      order: 80,
      permission: "jobs:read",
      component: lazy(() => import("./jobs-tab")),
    },
  ],
  serverSections: [
    {
      id: "tasks",
      order: 60,
      permission: "jobs:read",
      component: lazy(() => import("./server-tasks")),
    },
  ],
  commands: () => [{ label: "Jobs", hint: "Workspace", href: "/jobs" }],
});
