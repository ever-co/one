import { definePlugin } from "@ever-one/plugin-sdk";
import Globe from "lucide-solid/icons/globe";
import { lazy } from "solid-js";
import { hasADomain } from "./checks";

export default definePlugin({
  id: "domains",
  name: "Domains",
  projectCards: [{ id: "domains", order: 50, component: lazy(() => import("./project-card")) }],
  // A resource's routes, the hosts they answer on servers and their maintenance (spec H06).
  resourceTabs: [
    {
      id: "networking",
      label: "Networking",
      kinds: ["app"],
      order: 40,
      permission: "domains:read",
      component: lazy(() => import("./networking-tab")),
    },
  ],
  checklist: [
    {
      id: "first-domain",
      label: "Add a domain",
      description: "Serve a project at your own address.",
      href: "/domains",
      order: 40,
      permission: "domains:read",
      done: hasADomain,
    },
  ],
  routes: [
    { path: "/domains", component: lazy(() => import("./pages/team-domains")) },
    // A gated app's sign-in (spec H06 decision 4a): a visitor lands here, signed in by the shell.
    { path: "/gate", component: lazy(() => import("./pages/gate")) },
    {
      path: "/projects/:projectId/domains",
      component: lazy(() => import("./pages/project-domains")),
    },
  ],
  nav: [
    {
      label: "Domains",
      href: "/domains",
      icon: Globe,
      group: "workspace",
      section: "network",
      order: 50,
      permission: "domains:read",
    },
    {
      label: "Domains",
      href: "/projects/:projectId/domains",
      icon: Globe,
      group: "project",
      section: "network",
      order: 50,
      permission: "domains:read",
    },
  ],
  commands: () => [{ label: "Add a domain", href: "/domains" }],
});
