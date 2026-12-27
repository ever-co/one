import { definePlugin, redirectTo, scopedWorkspace } from "@ever-one/plugin-sdk";
import { lazy } from "solid-js";

export default definePlugin({
  id: "account",
  name: "Account",
  routes: [
    { path: "/settings/account", component: lazy(() => import("./pages/account-settings")) },
    { path: "/account", component: redirectTo("/settings/account") },
  ],
  accountMenu: [
    { label: "Account settings", href: "/settings/account", order: 10 },
    { label: "API keys", href: "/settings/account?tab=api-keys", order: 20 },
  ],
  // The palette reads this reactively. A session from a team's identity provider reaches that
  // team only, and the API refuses account settings to it, so they are not offered.
  commands: () =>
    scopedWorkspace()
      ? []
      : [
          { label: "Account settings", href: "/settings/account" },
          {
            label: "Create an API key",
            href: "/settings/account?tab=api-keys",
          },
        ],
});
