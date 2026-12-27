import { api, can, definePlugin, me, useLiveQuery } from "@ever-one/plugin-sdk";
import Rocket from "lucide-solid/icons/rocket";
import ShieldCheck from "lucide-solid/icons/shield-check";
import Webhook from "lucide-solid/icons/webhook";
import { type Accessor, createRoot, lazy } from "solid-js";

let waiting: Accessor<number | undefined> | undefined;

/**
 * How many approval requests wait in the active team (spec 044 decision 27's badge), live on
 * its `approvals` topic. One query for the whole app, made the first time the nav asks.
 */
function waitingApprovals(): number | undefined {
  if (!waiting) {
    waiting = createRoot(() => {
      const workspace = () => (can("approvals:read") ? me()?.workspace.id : undefined);
      const [pending] = useLiveQuery(
        () =>
          workspace()
            ? api.get<unknown[]>("/v1/approvals/requests?state=pending")
            : Promise.resolve([]),
        () => (workspace() ? [`approvals:${workspace()}`] : []),
      );
      return () => (pending.error ? undefined : pending()?.length);
    });
  }
  return waiting();
}

export default definePlugin({
  id: "deployments",
  name: "Deployments",
  routes: [
    { path: "/deployments", component: lazy(() => import("./pages/team-deployments")) },
    // Approvals (spec 044): the inbox, and an environment's rule.
    { path: "/approvals", component: lazy(() => import("./pages/approvals")) },
    {
      path: "/approvals/rules/:environment",
      component: lazy(() =>
        import("./pages/approvals").then((m) => ({ default: m.EnvironmentRule })),
      ),
    },
    {
      path: "/projects/:projectId/deployments",
      component: lazy(() => import("./pages/project-deployments")),
    },
    {
      path: "/projects/:projectId/deployments/:deploymentId",
      component: lazy(() => import("./pages/deployment-detail")),
    },
    {
      path: "/projects/:projectId/deploy-hooks",
      component: lazy(() => import("./pages/deploy-hooks")),
    },
  ],
  // A resource's deployments, with its rollback and promotion (spec 031 decision 26).
  resourceTabs: [
    {
      id: "deployments",
      label: "Deployments",
      kinds: "*",
      order: 22,
      permission: "deployments:read",
      component: lazy(() => import("./tabs/resource-deployments")),
    },
  ],
  nav: [
    {
      label: "Approvals",
      href: "/approvals",
      icon: ShieldCheck,
      badge: waitingApprovals,
      group: "workspace",
      section: "activity",
      order: 31,
      permission: "approvals:read",
    },
    {
      label: "Deployments",
      href: "/deployments",
      icon: Rocket,
      group: "workspace",
      section: "activity",
      order: 30,
      permission: "deployments:read",
    },
    {
      label: "Deployments",
      href: "/projects/:projectId/deployments",
      icon: Rocket,
      group: "project",
      section: "deliver",
      order: 30,
      pin: 30,
      permission: "deployments:read",
    },
    {
      label: "Deploy hooks",
      href: "/projects/:projectId/deploy-hooks",
      icon: Webhook,
      group: "project",
      section: "deliver",
      order: 32,
      permission: "deployments:read",
    },
  ],
  commands: () => [{ label: "All deployments", href: "/deployments" }],
});
