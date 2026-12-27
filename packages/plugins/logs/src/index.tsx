import { definePlugin } from "@ever-one/plugin-sdk";
import ScrollText from "lucide-solid/icons/scroll-text";
import { lazy } from "solid-js";

export default definePlugin({
  id: "logs",
  name: "Logs",
  routes: [
    { path: "/logs", component: lazy(() => import("./pages/team-logs")) },
    { path: "/projects/:projectId/logs", component: lazy(() => import("./pages/project-logs")) },
  ],
  nav: [
    {
      label: "Logs",
      href: "/logs",
      icon: ScrollText,
      group: "workspace",
      section: "observe",
      order: 40,
      permission: "logs:read",
    },
    {
      label: "Logs",
      href: "/projects/:projectId/logs",
      icon: ScrollText,
      group: "project",
      section: "observe",
      order: 40,
      permission: "logs:read",
    },
  ],
  commands: () => [{ label: "Logs", href: "/logs" }],
});
