import { api, definePlugin, redirectTo } from "@ever-one/plugin-sdk";
import FolderGit2 from "lucide-solid/icons/folder-git-2";
import LayoutDashboard from "lucide-solid/icons/layout-dashboard";
import LayoutGrid from "lucide-solid/icons/layout-grid";
import Library from "lucide-solid/icons/library";
import { lazy } from "solid-js";

export type { Project } from "./shared";

export default definePlugin({
  id: "projects",
  name: "Projects",
  routes: [
    { path: "/", component: lazy(() => import("./pages/landing")) },
    { path: "/overview", component: lazy(() => import("./pages/overview")) },
    // The stable URLs (R11).
    { path: "/dashboard", component: redirectTo("/") },
    { path: "/projects", component: redirectTo("/") },
    { path: "/projects/new", component: lazy(() => import("./pages/new-project")) },
    { path: "/projects/:projectId", component: lazy(() => import("./pages/project")) },
    { path: "/settings/registry", component: lazy(() => import("./pages/registry-settings")) },
  ],
  nav: [
    {
      label: "Overview",
      href: "/overview",
      icon: LayoutDashboard,
      group: "workspace",
      order: 5,
      pin: 10,
    },
    { label: "Projects", href: "/", icon: LayoutGrid, group: "workspace", order: 10, pin: 20 },
    {
      label: "Overview",
      href: "/projects/:projectId",
      icon: FolderGit2,
      group: "project",
      order: 10,
      pin: 10,
    },
    {
      label: "Git & registry",
      href: "/settings/registry",
      icon: Library,
      group: "team",
      order: 300,
      permission: "projects:read",
    },
  ],
  overviewCards: [{ id: "projects", order: 10, component: lazy(() => import("./overview-card")) }],
  checklist: [
    {
      id: "first-project",
      label: "Create a project",
      description: "A project holds what you run, per environment.",
      href: "/projects/new",
      order: 10,
      permission: "projects:create",
      done: async () =>
        (await api.get<{ projects: unknown[] }>("/v1/projects")).projects.length > 0,
    },
  ],
  // The project picker of the header's breadcrumb.
  scopeSwitchers: [{ id: "project", order: 10, component: lazy(() => import("./switcher")) }],
  commands: () => [
    { label: "New project", href: "/projects/new" },
    { label: "Import a repository", href: "/projects/new?tab=import" },
    {
      label: "Git & registry",
      hint: "Team",
      href: "/settings/registry",
    },
  ],
});
