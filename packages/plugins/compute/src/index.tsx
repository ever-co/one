import { can, definePlugin, redirectTo } from "@ever-one/plugin-sdk";
import Cloud from "lucide-solid/icons/cloud";
import Cpu from "lucide-solid/icons/cpu";
import Server from "lucide-solid/icons/server";
import ServerPlus from "lucide-solid/icons/server-plus";
import Target from "lucide-solid/icons/target";
import { lazy } from "solid-js";
import { hasATarget } from "./checks";

export default definePlugin({
  id: "compute",
  name: "Compute",
  routes: [
    { path: "/settings/compute", component: lazy(() => import("./pages/team-compute")) },
    // Infrastructure: targets, servers and clouds are the team's, not settings.
    { path: "/infrastructure/targets", component: lazy(() => import("./pages/targets")) },
    { path: "/infrastructure/servers", component: lazy(() => import("./pages/servers")) },
    {
      path: "/infrastructure/servers/:serverId",
      component: lazy(() => import("./pages/server")),
    },
    { path: "/infrastructure/clouds", component: lazy(() => import("./pages/clouds")) },
    { path: "/infrastructure/rentals", component: lazy(() => import("./pages/rentals")) },
    { path: "/settings/compute/targets", component: redirectTo("/infrastructure/targets") },
    { path: "/org/compute", component: redirectTo("/settings/compute") },
    {
      path: "/projects/:projectId/compute",
      component: lazy(() => import("./pages/project-compute")),
    },
  ],
  nav: [
    {
      label: "Compute",
      href: "/settings/compute",
      icon: Cpu,
      group: "team",
      order: 250,
      permission: "compute:read",
    },
    {
      label: "Targets",
      href: "/infrastructure/targets",
      icon: Target,
      group: "workspace",
      section: "infrastructure",
      order: 10,
      permission: "compute:read",
    },
    {
      label: "Servers",
      href: "/infrastructure/servers",
      icon: Server,
      group: "workspace",
      section: "infrastructure",
      order: 20,
      permission: "compute:read",
    },
    {
      label: "Cloud providers",
      href: "/infrastructure/clouds",
      icon: Cloud,
      group: "workspace",
      section: "infrastructure",
      order: 30,
      permission: "compute:read",
    },
    {
      label: "Rentals",
      href: "/infrastructure/rentals",
      icon: ServerPlus,
      group: "workspace",
      section: "infrastructure",
      order: 40,
      permission: "compute:read",
    },
    {
      label: "Compute",
      href: "/projects/:projectId/compute",
      icon: Cpu,
      group: "project",
      section: "configure",
      order: 70,
      permission: "compute:read",
    },
  ],
  overviewCards: [
    {
      id: "infrastructure",
      order: 40,
      permission: "compute:read",
      component: lazy(() => import("./overview-card")),
    },
  ],
  checklist: [
    {
      id: "first-target",
      label: "Attach a server",
      description: "Resources run once there is a target to place them on.",
      href: "/infrastructure/servers",
      order: 30,
      permission: "compute:read",
      done: hasATarget,
    },
  ],
  commands: () => [
    { label: "Compute", hint: "Team", href: "/settings/compute" },
    ...(can("compute:read")
      ? [{ label: "Rentals", hint: "Infrastructure", href: "/infrastructure/rentals" }]
      : []),
    {
      label: "Targets",
      hint: "Infrastructure",
      href: "/infrastructure/targets",
    },
  ],
});
