import { definePlugin, onZeroProject } from "@ever-one/plugin-sdk";
import SquareTerminal from "lucide-solid/icons/square-terminal";
import { lazy } from "solid-js";

export default definePlugin({
  id: "console",
  name: "Console",
  routes: [
    { path: "/console", component: lazy(() => import("./pages/console-index")) },
    { path: "/console/:projectId", component: lazy(() => import("./pages/project-console")) },
  ],
  nav: [
    {
      label: "Console",
      href: "/console",
      icon: SquareTerminal,
      group: "workspace",
      section: "zero",
      order: 20,
      permission: "console:read",
    },
    {
      label: "Console",
      href: "/console/:projectId",
      icon: SquareTerminal,
      group: "project",
      section: "zero",
      when: onZeroProject,
      order: 20,
      permission: "console:read",
    },
  ],
  commands: () => [{ label: "Open the console", href: "/console" }],
});
