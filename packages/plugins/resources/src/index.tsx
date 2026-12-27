import { api, definePlugin } from "@ever-one/plugin-sdk";
import Boxes from "lucide-solid/icons/boxes";
import Layers from "lucide-solid/icons/layers";
import Network from "lucide-solid/icons/network";
import { lazy } from "solid-js";
import { hasAResource } from "./checks";
import { matchHosting, type PaletteResource, pastedResource } from "./palette";

export {
  type Environment,
  KindIcon,
  type Phase,
  PhaseBadge,
  type Resource,
  ResourceHeader,
} from "./shared";

/**
 * The resource model's pages (spec 022 / H01): a project's environments, its resources, and one
 * resource's page. The page's tabs come from the `resourceTabs` region (spec 046 decision 10):
 * this plugin registers the ones every kind has, and a feature plugin adds its own for the kinds
 * it serves (Logs 30, Metrics 40, Networking 50, Variables 60, Volumes 70, Terminal 90).
 */
export default definePlugin({
  id: "resources",
  name: "Resources",
  routes: [
    {
      path: "/projects/:projectId/environments",
      component: lazy(() => import("./pages/environments")),
    },
    {
      path: "/projects/:projectId/resources",
      component: lazy(() => import("./pages/resources")),
    },
    {
      // The read-only canvas of one environment.
      path: "/projects/:projectId/canvas",
      component: lazy(() => import("./pages/canvas")),
    },
    {
      // The readable address of a resource; the tab is a segment so a view can be shared.
      path: "/projects/:projectId/env/:env/r/:name/:tab?",
      component: lazy(() => import("./pages/resource")),
    },
    {
      // The permalink: an id survives a rename or a move.
      path: "/r/:resourceId/:tab?",
      component: lazy(() => import("./pages/resource-link")),
    },
  ],
  nav: [
    {
      label: "Resources",
      href: "/projects/:projectId/resources",
      icon: Boxes,
      group: "project",
      // A resource's page lives under /env/, and the list filters by the header's environment.
      match: ["/projects/:projectId/env/"],
      environments: true,
      order: 25,
      pin: 20,
      permission: "resources:read",
    },
    {
      label: "Environments",
      href: "/projects/:projectId/environments",
      icon: Layers,
      group: "project",
      order: 26,
      permission: "resources:read",
    },
    {
      label: "Canvas",
      href: "/projects/:projectId/canvas",
      icon: Network,
      group: "project",
      environments: true,
      order: 27,
      permission: "resources:read",
    },
  ],
  // The palette finds the project's resources and environments (`production/web`), and opens a
  // pasted resource id from anywhere.
  commandSearch: {
    group: "Resources",
    search: async (query, signal, scope) => {
      const pasted = pastedResource(query);
      if (pasted) return [pasted];
      const project = scope?.projectId;
      if (!project) return [];
      const p = encodeURIComponent(project);
      const [list, envs] = await Promise.all([
        api.get<PaletteResource[]>(`/v1/resources?project=${p}`, { signal }),
        api
          .get<{ name: string }[]>(`/v1/resources/environments?project=${p}`, { signal })
          .catch(() => []),
      ]);
      return matchHosting(
        project,
        list,
        envs.map((e) => e.name),
        query,
      );
    },
  },
  overviewCards: [
    {
      id: "resources",
      order: 20,
      permission: "resources:read",
      component: lazy(() => import("./cards").then((m) => ({ default: m.ResourcesOverviewCard }))),
    },
  ],
  projectCards: [
    {
      id: "resources",
      order: 10,
      component: lazy(() => import("./cards").then((m) => ({ default: m.ResourcesProjectCard }))),
    },
  ],
  checklist: [
    {
      id: "first-resource",
      label: "Add a resource",
      description: "An app, a database, a job or a volume in one of your projects.",
      href: "/",
      order: 20,
      permission: "resources:read",
      done: hasAResource,
    },
  ],
  // The environment picker of the header's breadcrumb, inside a project.
  scopeSwitchers: [
    {
      id: "environment",
      order: 20,
      needsProject: true,
      component: lazy(() => import("./env-switcher")),
    },
  ],
  resourceTabs: [
    {
      id: "overview",
      label: "Overview",
      kinds: "*",
      order: 10,
      component: lazy(() => import("./tabs/overview")),
    },
    {
      id: "processes",
      label: "Processes",
      // The kinds that run processes on a target (spec 026 / H05).
      kinds: ["app", "stack"],
      order: 12,
      component: lazy(() => import("./tabs/processes")),
    },
    {
      id: "spec",
      label: "Spec",
      kinds: "*",
      order: 15,
      component: lazy(() => import("./tabs/spec")),
    },
    {
      id: "releases",
      label: "Releases",
      kinds: "*",
      order: 20,
      component: lazy(() => import("./tabs/releases")),
    },
    {
      id: "operations",
      label: "Operations",
      kinds: "*",
      order: 48,
      permission: "programs:read",
      component: lazy(() => import("./tabs/operations")),
    },
    {
      id: "settings",
      label: "Settings",
      kinds: "*",
      order: 100,
      component: lazy(() => import("./tabs/settings")),
    },
  ],
});
