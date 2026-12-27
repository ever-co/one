import { definePlugin, redirectTo } from "@ever-one/plugin-sdk";
import KeyRound from "lucide-solid/icons/key-round";
import Variable from "lucide-solid/icons/variable";
import Vault from "lucide-solid/icons/vault";
import { lazy } from "solid-js";

export default definePlugin({
  id: "secrets",
  name: "Secrets",
  routes: [
    { path: "/secrets", component: lazy(() => import("./pages/team-secrets")) },
    { path: "/team/secrets", component: redirectTo("/secrets") },
    {
      path: "/secrets/variables",
      component: lazy(() => import("./pages/workspace-variables")),
    },
    { path: "/secrets/managers", component: lazy(() => import("./pages/managers")) },
    {
      path: "/projects/:projectId/variables",
      component: lazy(() => import("./pages/project-variables")),
    },
    {
      path: "/projects/:projectId/secrets",
      component: lazy(() => import("./pages/project-secrets")),
    },
  ],
  nav: [
    {
      // The team's shared secrets, variables and managers are team settings; a project's own
      // variables and secrets sit under its Configure.
      label: "Secrets",
      href: "/secrets",
      icon: KeyRound,
      group: "team",
      order: 320,
      permission: "secrets:read",
    },
    {
      label: "Shared variables",
      href: "/secrets/variables",
      icon: Variable,
      group: "team",
      order: 321,
      permission: "secrets:read",
    },
    {
      label: "Secret managers",
      href: "/secrets/managers",
      icon: Vault,
      group: "team",
      order: 322,
      permission: "secrets:read",
    },
    {
      label: "Variables",
      href: "/projects/:projectId/variables",
      icon: Variable,
      group: "project",
      section: "configure",
      order: 59,
      permission: "secrets:read",
    },
    {
      label: "Secrets",
      href: "/projects/:projectId/secrets",
      icon: KeyRound,
      group: "project",
      section: "configure",
      order: 60,
      permission: "secrets:read",
    },
  ],
  commands: () => [
    { label: "Team secrets", href: "/secrets" },
    { label: "Shared variables", href: "/secrets/variables" },
    { label: "Secret managers", href: "/secrets/managers" },
  ],
});
